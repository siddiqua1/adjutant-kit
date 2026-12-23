# adjutant-kit

Shared Rust building blocks for companion applications: programs that run on a person's own computer, show their interface in the browser, watch the traffic of another application, and run long calculations. An application brings its subject. The kit brings everything that such applications have in common. It is available under the [MIT License](LICENSE).

## What is in it

| Crate | What it does |
| --- | --- |
| `adjkit-core` | Names, version information, data folder, settings, accounts, and removal of private data |
| `adjkit-obs` | Logs, diagnostics for bug reports, activity list, and telemetry that people can turn off |
| `adjkit-sched` | Regular tasks, jobs with progress and a queue, and an orderly end for all of them |
| `adjkit-compute` | Shares the processor and graphics cards between calculations |
| `adjkit-server` | Runs the whole application: web server, live updates of open pages, common routes, and restarts |
| `adjkit-net` | Intercepting proxy with its certificate authority, PAC script, system proxy, and recordings |
| `adjkit-android` | Finds devices and emulators, and connects them to the proxy |
| `adjkit-release` | Signed releases, data packs, and the updater |
| `adjkit-remote` | Server for releases and telemetry of several applications |
| `adjkit-build` | Build script helper for version information and the files of the user interface |
| `adjutant-kit` | All of the above behind one dependency, with a feature for each part |

Calculations on a remote server and the control of autonomous workflows (`adjkit-control`) are planned, but do not exist yet.

## Try it

```bash
cargo run -p sample-companion
```

This starts the [sample application](examples/sample-companion). It counts prime numbers, which stands for any long calculation, and shows live progress, settings, regular tasks, the activity list, diagnostics, updates, and restarts in less than 300 lines of Rust.

## Documentation

- [Moving an application to the kit](docs/adoption.md), one step at a time
- [Local server](docs/local-server.md): the addresses that every application offers to its pages
- [Remote server](docs/remote-server.md): how to run it and publish releases
- [Architecture](docs/architecture.md): how the parts fit together, and why
- `cargo doc --workspace --all-features --no-deps --open` for everything else

## Use it in another repository

Depend on the `main` branch, so that builds work on every computer:

```toml
[workspace.dependencies]
adjkit-core = { git = "https://github.com/siddiqua1/adjutant-kit.git", branch = "main" }
adjkit-obs = { git = "https://github.com/siddiqua1/adjutant-kit.git", branch = "main" }
```

To work on both repositories at once, tell Cargo to use your local copy of the kit. Put this into `.cargo/config.toml` of the other repository, and keep that file out of Git. List every crate of the kit that you use:

```toml
[patch."https://github.com/siddiqua1/adjutant-kit.git"]
adjkit-core = { path = "../adjutant-kit/crates/adjkit-core" }
adjkit-obs = { path = "../adjutant-kit/crates/adjkit-obs" }
```

## Work on the kit

[AGENTS.md](AGENTS.md) has the rules of this repository. The most important one: nothing in here may refer to a particular application. Run all checks before every commit:

```bash
./scripts/check.sh
```

GitHub runs the same checks on Windows, Linux, and macOS after every push.
