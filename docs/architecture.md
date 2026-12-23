# `adjutant-kit` Architecture Specification

## 1. Purpose & Public Boundary

`adjutant-kit` provides a shared, strictly domain-agnostic foundation for companion applications that capture live network/device traffic, manage local account state, run local or remote compute jobs (CPU, GPU, or hybrid), keep themselves up to date, and coordinate autonomous control planes. Section 10 lists which of this exists.

Because this repository is **public and MIT-licensed**, every crate, trait, configuration schema, test fixture, and protocol type in `adjutant-kit` must remain 100% free of downstream application names, target hosts, private keys, or domain-specific mechanics. Downstream plugins supply domain identifiers (`PluginId`), endpoints, decoders, and compute kernels through typed traits and Cargo features.

---

## 2. Crates & Layering

Each crate only depends on crates further up in this table, so an application can start with the first ones.

| Crate | Depends on | Scope |
| --- | --- | --- |
| `adjkit-build` | – | **Build scripts.** Version information from Git, and a list of the user interface's files for embedding. |
| `adjkit-core` | – | **Sync and HTTP-free.** `AppIdentity`, `PluginId`, `AccountId`, `SourceIdentity`, `ExecutionTarget`, `BuildInfo`, `SettingsRegistry`, data folder with atomic I/O, `AccountStore`, `BackoffPolicy`, `RedactionPolicy`. |
| `adjkit-compute` | – | **What calculations run on.** `CpuPool` (shared `rayon` threads), `DevicePool` (graphics cards for one calculation at a time), `AdaptiveSplit` (divides batches between both). |
| `adjkit-sched` | core | **When work runs.** `TaskGroup` (orderly end), `Scheduler` (regular tasks with retry), `Debouncer`, `JobRunner` with lanes (queue, cancel, stop with the best result, time limit, progress, history). |
| `adjkit-obs` | core, sched | **What an application shows about itself.** Redacted logs, `DiagnosticsBuilder`, `ActivityFeed`, `Telemetry`. |
| `adjkit-net` | core | **Captured traffic.** `CaptureBus`, `InterceptingProxy`, `CertStore`, `PacHostRegistry`, `SystemProxyGuard`, `SessionRecorder`. |
| `adjkit-android` | core | **Devices.** `DeviceWatcher` finds devices and emulators through ADB and connects each of them to a listener of its own. |
| `adjkit-release` | core, sched | **Releases.** Signed `ReleaseManifest`, `PackStore`, `Updater`. |
| `adjkit-server` | core, sched, obs, release | **The local application.** `run`, `Host`, `Site`, `LiveState`, `OriginGuard`, embedded user interface, common routes. |
| `adjkit-remote` | core, obs, release | **The hosted server.** Releases and telemetry of several applications below `/v1/apps/{app_id}/…`. |
| `adjutant-kit` | all | Re-exports everything behind one Cargo feature per crate. |

`adjkit-net` and `adjkit-android` do not depend on each other or on the server. The application connects them: it opens a proxy listener when the watcher asks for one, see `DeviceHost`.

Two conventions hold everywhere:

- **Ending.** Whatever runs in the background takes a `CancellationToken` or a `TaskGroup`, and is done when its future or `shutdown` returns. Nothing is left running on its own.
- **Telling.** Whatever has a state offers a snapshot and a way to wait for changes (`status()` and `subscribe()`). The server turns both into a live topic for the pages.

---

## 3. Plugin & Packaging Model

### Compiled-in Feature Plugins & Thin vs. Fat Clients
Because Rust does not provide a stable ABI for dynamically loaded `cdylib` plugins sharing async runtimes and GPU contexts, plugins are composed at compile time via additive Cargo features:

- **Plugin selection**: `plugin-<name>` gates routes, UI views, protocol DTOs, and account/capture adapters for a given downstream plugin.
- **Local compute separation**: `plugin-<name>-local-compute` (and workspace-wide `gpu`, `live-proxy`, `ui-embed`, `updater`, `telemetry`) enables heavy calculations and `wgpu` kernels. Thin client builds omit `*-local-compute`, which keeps the binary small and licensing clean. They will delegate calculations to a remote server once that exists, see section 9.
- **Host composition**: Individual binaries enable a single plugin and also offer its routes directly below `/api/` (`Site::main_plugin`). Combined multi-plugin binaries run in a **single process on a single HTTP port** with namespaced plugin routes (`/api/plugins/<plugin_id>/*`) alongside shared system routes (`/api/system/*`), routed over a single host-matched MITM proxy plus per-device Android listeners.

---

## 4. Split-Version Updater & Data Packs

`adjkit-remote` serves one release manifest per application. It separates the version of the core from those of plugins and data packs:

```json
{
  "schema_version": 1,
  "app_id": "sample-app",
  "generated_at": "2026-01-31T12:00:00Z",
  "core_version": "1.1.0",
  "downloads": {
    "windows-x86_64": { "file_name": "sample-app-1.1.0.exe", "sha256": "…", "size_bytes": 12345678 }
  },
  "plugins": {
    "example-plugin": {
      "version": "0.3.0",
      "data_packs": {
        "default": { "version": "100", "file_name": "example-plugin-100.pack", "sha256": "…", "size_bytes": 2345678 }
      }
    }
  }
}
```

- **Trust**: The manifest is signed with Ed25519. Applications contain the public key and refuse everything that is not covered by the signature: another application, an older release than the one seen before, or a file with another size or checksum. Several keys can be trusted at once, so that a key can be replaced. All addresses need HTTPS, so that nobody can keep newer releases away unnoticed.
- **Gating rule**:
  - A change to `core_version` **always** triggers a client update prompt/flow.
  - A change to a plugin's `version` triggers an update **only if that plugin is compiled/enabled** in the running client; updates to disabled plugins are ignored.
  - Data packs update independently per active plugin/region. Each version has a folder of its own, and the switch to it is atomic.
- **Replacing the application**: The new program takes the place of the running one, which is renamed. The restart starts the new one. If it cannot be started, the old one is put back.
- **Known problems**: Advisories reach people without a new version, limited to the versions that are affected.

---

## 5. Scoped Settings & Account Management

### Self-Describing Settings (`adjkit-core::settings`)
Every setting is described once via `SettingDescriptor`:
- **Scope**: `SettingScope::Global` (owned by kit core, readable by all plugins via `GlobalSettingsView`) or `SettingScope::Plugin(PluginId)` (owned by a specific plugin).
- **Tier**: `SettingTier::Basic` or `SettingTier::Advanced`.
- **Clarity guarantee**: Every descriptor carries a human-readable `label`, a concise one-line `summary`, and a detailed `explanation` that demystifies technical jargon and trade-offs. `SettingsRegistry` enforces non-empty `explanation` strings on all `Advanced` settings.
- **Transport independence**: UIs (web SPAs, future desktop GUIs, and CLIs) can render settings dynamically from the serialized descriptor list without duplicating help copy or bounds validation.

### Data Folder (`adjkit-core::data_dir`)
Everything that an application stores is in one folder, and people can move it. The exception is `private_dir()`, which is for private keys and for settings of the system that have to be restored. It stays in the profile of the person, because other accounts of the computer can often read folders elsewhere.

### Multi-Account Registry (`adjkit-core::accounts`)
`AccountStore` manages multiple `AccountProfile` entries across plugins under `<data_dir>/accounts/registry.json`, isolating per-account mutable state under `<data_dir>/plugins/<plugin_id>/accounts/<account_id>`. External account keys are hashed via SHA-256 (`hash_external_account_key`) before appearing in diagnostics or directory names.

---

## 6. Observability & Privacy Guarantees

1. **Redaction-first `RedactionPolicy` (`adjkit-core::redact`)**:
   - Built-in defaults scrub credentials in headers, URLs, JSON fields, and key files, as well as home folders (→ `<HOME>`). Applications add field names, substrings, and exact secrets that only they know.
   - `scan_for_violations` operates **fail-closed** on raw bytes and parsed JSON trees. Whatever the policy redacts also passes its scan.
2. **Logs (`adjkit-obs::logging`)**:
   - Every line that goes to stderr or to the daily JSON files (`<data_dir>/logs/<app_id>.log.YYYY-MM-DD`) is redacted first. Panics are logged as well.
   - Files older than `retention_days` (default `7`) are deleted, and so are the oldest ones above `max_total_bytes` (default 50 MiB). This also happens while the application runs, so one that is never closed does not fill the disk.
3. **Diagnostics (`adjkit-obs::diagnostics`)**: `DiagnosticsBuilder` assembles the archive in memory and scans every entry and its name. Any violation means that there is no archive at all.
4. **Telemetry (`adjkit-obs::telemetry`)**:
   - Off means off: nothing is recorded, waiting events are deleted, and a running upload is stopped. If the file with the choice is damaged, telemetry stays off.
   - A `TelemetrySchema` lists every event and field that may be sent. The remote server checks the same schema again.
   - Events wait in `<data_dir>/telemetry/waiting.jsonl` and are only removed once the server has them. Every event has an id, so the server can drop duplicates.

---

## 7. Capture & Source Identity (`adjkit-net`, `adjkit-android`)

Desktop proxies and mobile/emulator attachments feed one **`SourceIdentity`-tagged exchange envelope stream**, the `CaptureBus`:

- **Never in the way**: Producers do not wait for the consumer. If it is too slow, old exchanges are dropped, and it is told how many of which source.
- **Proxy**: `InterceptingProxy` decrypts only the hosts in the `PacHostRegistry` and passes on everything else untouched. It is built directly on `hyper`, so that all connections end with the application and no complete address gets into the log.
- **Certificates**: Every installation has its own certificate authority (`CertStore`). An existing one is never replaced. Its key belongs in `private_dir()`.
- **System proxy**: `SystemProxyGuard` notes the old settings on disk before it changes them. After a crash, the next start restores them. It does not touch settings that somebody else changed in the meantime, and an old proxy on this computer only comes back if its program still runs. `is_active` tells whether the traffic still arrives.
- **Android / Emulator Attribution**: `DeviceWatcher` binds a listener of its own to every device, so traffic from several instances of the same target application is attributed *before* higher-level parsing. Its changes to a device are noted on disk first and undone at the end, or in the next run if the device was gone by then. The one exception is the root access that installing a certificate needs: it stays until the device restarts.
- **Session Recording**: `SessionRecorder` writes scrubbed JSONL for offline replay and bug reproduction. It keeps JSON and web forms; other text only on request.

---

## 8. Local & Remote Backend

- **Stack**: `axum 0.8`, `tokio`, `clap 4`, and `reqwest 0.12` with rustls.
- **Local host (`adjkit-server`)**: `run` covers the life of an application from start to restart. The common routes are listed in [local-server.md](local-server.md).
- **Who may connect**: By default, only this computer. `OriginGuard` refuses requests of other websites, and of names that merely point to this computer. A development server has to be allowed explicitly with `--dev-origin`. There is no login, so `--bind` opens the application to everyone in the network.
- **Live state**: Pages show the newest value of each topic. A slow page skips values in between but never misses the last one, and a page that connects needs no further requests. The seam is plain JSON, so a desktop shell (such as Tauri) can replace the browser later without a change to the Rust core.
- **Multi-App Remote Service (`adjkit-remote`)**: Signed releases, downloads, and telemetry below `/v1/apps/{app_id}/…`. Telemetry is limited per address. Downloads are left to the reverse proxy or a content network. See [remote-server.md](remote-server.md).

---

## 9. Compute Scheduling, Offload & Control Plane

### Local Compute
When multiple compute-capable plugins coexist in one process, global thread pools and GPU singletons would contend for cores and VRAM. Two questions are kept apart:

- **When does a job run?** Lanes of the `JobRunner` (`adjkit-sched`) decide how many jobs run at once and what happens to the next one: refuse it, queue it, or replace the running one.
- **What does it run on?** All plugins share one `CpuPool` and one `DevicePool` (`adjkit-compute`). A graphics card belongs to one calculation at a time. Contexts that nobody uses can be closed to free their memory.

### Plain-Language Unified Job Streaming
All jobs have one lifecycle:

`queued` → `started` → throttled `progress` → `finished` | `stopped` | `timed_out` | `cancelled` | `failed`

Each `JobProgress` carries plain-language UI fields (`stage_label`, `status_summary`, optional `fraction`, optional `eta_ms`, `execution_target`, `best_result_summary`) alongside optional metrics where each one carries a label, formatted value, and human-readable tooltip explanation, and optional structured `details` for pages that draw something of their own.

### Remote Offload (planned)
Not implemented yet. Requesters submit only compact typed job inputs plus `(plugin_id, protocol_version, data_version)`. The remote server owns and caches the authoritative data snapshots and returns structured `IncompatibleVersion` or `MissingData` errors on mismatch so clients can prompt for updates or fall back to local execution when compiled in. The routes (`/v1/apps/{app_id}/compute/…`) are opt-in and protected by bearer tokens plus per-client concurrency and wall-clock quotas.

`ExecutionTarget`, `JobProgress`, and the `router` of `adjkit-remote`, which can be merged with more routes, are ready for this.

### Autonomous Control Plane (`adjkit-control`, planned)
Not implemented yet. Reusable instance management, serialized command/action lanes, idempotency receipts, monotonic source-to-instance fencing checks, and structured evidence bundle generation for autonomous workflows.

---

## 10. Status & Mainline Consumption

| Part | Status |
| --- | --- |
| `adjkit-core`, `adjkit-obs`, `adjkit-sched`, `adjkit-build` | Implemented |
| `adjkit-net`, `adjkit-android` | Implemented |
| `adjkit-server`, `adjkit-release`, `adjkit-remote` | Implemented |
| `adjkit-compute` | Local compute implemented, remote offload planned |
| `adjkit-control` | Planned |

Downstream workspaces track `branch = "main"` via Git dependencies in `Cargo.toml` and use gitignored local `[patch]` entries in `.cargo/config.toml` when co-developing against a local checkout of `adjutant-kit`. [adoption.md](adoption.md) describes how an existing application moves to the kit.
