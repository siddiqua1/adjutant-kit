# Repository Standards (`adjutant-kit`)

## Strict Domain-Agnostic Boundary

This is a **public, MIT-licensed platform repository**. Every file in this repository—code, comments, docstrings, tests, fixtures, documentation, commit messages, and issue text—must remain **100% plugin-agnostic and domain-agnostic**.

- Never reference downstream application names, publishers, private API hosts, decryption keys, protocol schemas, or domain mechanics.
- Use generic companion terminology (`app_id`, `plugin_id`, `example-plugin`, `sample-app`, `device-01`, `acct-alpha`).

## Layering & Purity Rules

- **`adjkit-core` stays lightweight, sync, and HTTP-free.** It must never depend on `tokio`, `reqwest`, `axum`, or network/proxy crates.
- **Keep optional heavy dependencies behind Cargo features** (e.g., `telemetry-http` in `adjkit-obs`), and keep `cargo check --workspace --no-default-features` green.
- **No `unsafe` code.** `[workspace.lints.rust] unsafe_code = "deny"` applies everywhere, including unit tests. Never call `std::env::set_var` in tests; design pure helper functions that accept configuration/environment inputs as arguments.

## Privacy & Observability Guarantees

- Logs, diagnostics archives, and telemetry payloads must pass through `RedactionPolicy` before leaving memory or reaching disk/network.
- Diagnostics bundle assembly is **fail-closed**: if any entry triggers `PrivacyViolation`, return an error and emit no partial archive.
- Do not commit secrets, tokens, or real user paths anywhere in fixtures or tests.

## Verification Gate

Always run `./scripts/check.sh` before finishing a task:

1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo test --workspace`
4. `cargo check --workspace --no-default-features`
