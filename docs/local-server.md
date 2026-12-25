# Local server

Every application that uses `adjkit-server` offers the addresses below. They are for the pages of the application itself. Other websites are refused, and by default other computers cannot connect at all.

There is no login. Every program and every account on this computer can use the application, and with `--bind`, so can every device that reaches the address. Only use that option in a network where you trust everyone.

The [sample application](../examples/sample-companion) uses most of them.

## Live values

`GET /api/system/events` is a stream of [server-sent events](https://developer.mozilla.org/docs/Web/API/Server-sent_events). A page that connects gets the newest value of every topic, and later every change. Each value is complete, so a page can simply show the last one it got. There is no need to load anything first or to ask again later.

| Topic | Value |
| --- | --- |
| `host` | Same as `/api/system/health` |
| `jobs` | Jobs that run, wait, or ended recently, with their progress |
| `tasks` | Regular tasks, when they run next, and why they failed |
| `activity` | What the application did recently |
| `settings` | All settings with their descriptions and values |
| `telemetry` | Whether usage statistics are sent |
| `update` | What the release server offers, and what the updater is doing |
| `<plugin_id>/<name>` | Whatever a plugin publishes with `host.live.for_plugin(&id).publish(name, &value)` |

- `?topics=jobs,update` limits the stream to some topics.
- `GET /api/system/state/{topic}` returns a single value, for scripts.
- The browser connects again on its own after a restart. If `run_id` in `host` is a new one, the page should reload itself, because the application may have been updated.

### In a page

The kit has a client for pages, which does all of this. It is a JavaScript module without dependencies.

```js
import { connect, request, whileVisible } from "/api/system/client.js";

connect(
  { jobs: showJobs, "example-plugin/latest": showLatest },
  (state) => showConnection(state), // "connecting", "live", "paused", or "lost"
);
await request("POST", "/api/calculations", { limit: 1000 });
```

Tools such as Vite need a copy of [`client.js`](../crates/adjkit-server/src/client.js) next to the files of the page. The documentation of `adjkit_server::CLIENT_JS` shows a test that tells when there is a newer one. TypeScript finds the types in the comments if `allowJs` is on.

**Browsers open at most six connections to an application, for all tabs together,** and every stream keeps one of them. An application opens its page at every start, and few people close the old tab. With six streams, no page gets an answer any more, and a seventh one does not even load. That is why `connect` only keeps its stream while the page is on the screen. A page that comes back gets the newest values at once. Until then its state is `connecting`, so it does not have to show an error.

Requests that take long keep a connection, too. `whileVisible` ends them when the page disappears and sends them again when it is back, so only use it for requests that change nothing:

```js
const report = await whileVisible((signal) => request("GET", "/api/report", undefined, signal));
```

## Requests

Request bodies are JSON. If something fails, the answer is `{"error": "…"}` with a text for people.

| Request | What it does |
| --- | --- |
| `GET /api/system/health` | Name, version, and start of the application |
| `GET /api/system/jobs` | All jobs |
| `GET /api/system/jobs/{id}` | One job |
| `GET /api/system/jobs/{id}/result` | Its result |
| `POST /api/system/jobs/{id}/stop` | Ends it early and keeps the best result so far |
| `DELETE /api/system/jobs/{id}` | Cancels it |
| `GET /api/system/tasks` | Regular tasks |
| `POST /api/system/tasks/{name}/run` | Runs one now, for example `update-check` |
| `GET /api/system/settings` | All settings |
| `POST /api/system/settings` | Changes one, see below |
| `GET /api/system/telemetry` | Whether usage statistics are sent |
| `POST /api/system/telemetry` | `{"enabled": false}` or `{"notice_dismissed": true}` |
| `GET /api/system/telemetry/waiting` | Exactly what will be sent next, so that people can check it |
| `GET /api/system/data-dir` | Where the application stores its data |
| `POST /api/system/data-dir` | `{"target": "D:\\Data"}` copies the data there and restarts, so that the new folder is used. A network folder is only possible with `--data-dir` |
| `GET /api/system/diagnostics` | ZIP file for a bug report, without private data |
| `POST /api/system/log-filter` | `{"filter": "debug"}` logs more until the application ends |
| `GET /api/system/update` | What the release server offers |
| `POST /api/system/update/install` | Installs the newest version as a job, and restarts |
| `POST /api/system/restart` | Restarts the application |
| `POST /api/system/exit` | Ends it |

Before people move their data, tell them that other accounts of the computer can often read folders outside of their profile. Private keys stay in the profile.

This changes a setting of a plugin. Settings of the whole application have `"scope": "global"` and no `plugin_id`. Without `value`, the setting goes back to its default.

```json
{
  "scope": "plugin",
  "plugin_id": "example-plugin",
  "key": "millions",
  "value": { "type": "integer", "value": 20 }
}
```

## Plugins

The routes of a plugin are below `/api/plugins/<plugin_id>/`. An application with a single plugin adds it with `Site::main_plugin`, and its routes are then also available directly below `/api/`.
