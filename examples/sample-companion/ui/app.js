import { connect, request } from "/api/system/client.js";

const PLUGIN = "example-plugin";
const get = (id) => document.getElementById(id);
const number = (value) => value.toLocaleString();
const time = (ms) => new Date(ms).toLocaleTimeString();

let job = null;

function showJobs(jobs) {
  const isActive = ({ state }) => state === "queued" || state === "running";
  job = jobs.find((job) => job.lane === "primes" && isActive(job)) ?? null;
  get("running").hidden = !job;
  get("settings").hidden = Boolean(job);
  const progress = job?.progress;
  const bar = get("progress");
  if (progress?.fraction === undefined) bar.removeAttribute("value");
  else bar.value = progress.fraction;
  const seconds = progress?.eta_ms && Math.ceil(progress.eta_ms / 1000);
  get("stage").textContent = progress?.stage_label ?? job?.label ?? "";
  get("summary").textContent = [progress?.status_summary, seconds && `about ${seconds} s left`]
    .filter(Boolean)
    .join(", ");
  get("best").textContent = progress?.best_result_summary ?? "";
  get("stop").disabled = Boolean(job?.is_stopping);
}

function showLatest({ limit, checked, primes }) {
  const extent = checked === limit ? "" : ` (stopped, the goal was ${number(limit)})`;
  get("latest").textContent = `${number(primes)} primes among ${number(checked)} numbers${extent}`;
}

function item(...parts) {
  const element = document.createElement("li");
  element.append(...parts);
  return element;
}

function showActivity(entries) {
  const items = entries.toReversed().map(({ timestamp_ms, level, subject, detail }) => {
    const element = item(`${time(timestamp_ms)} ${subject}: ${detail}`);
    element.className = level;
    return element;
  });
  get("activity").replaceChildren(...(items.length ? items : [item("Nothing yet.")]));
}

function showSettings({ descriptors, values }) {
  const setting = descriptors.find(({ key }) => key === "millions");
  const input = get("millions");
  get("millions-label").textContent = setting.label;
  input.min = setting.kind.min;
  input.max = setting.kind.max;
  input.value = (values.plugins?.[PLUGIN]?.millions ?? setting.default).value;
}

function showTelemetry({ enabled, obstacle, waiting_events }) {
  get("telemetry").checked = enabled;
  get("telemetry-note").textContent =
    obstacle === "no_endpoint"
      ? "This sample has no server for them, so nothing is ever sent."
      : obstacle
        ? "They were turned off when the application was started."
        : `${waiting_events} events are waiting.`;
}

function showUpdate({ release, activity, restart_needed, last_error }) {
  get("update").hidden = !release?.update_available;
  if (!release) return;
  get("update-title").textContent = `Version ${release.core_version} is available`;
  get("update-notes").textContent = release.release_notes ?? "";
  get("install").disabled = activity.kind !== "idle" || Boolean(restart_needed);
  get("update-problem").textContent = last_error ?? "";
}

function showTasks(tasks) {
  const items = tasks.map(({ name, running, next_run_epoch_ms, last_error }) => {
    const button = document.createElement("button");
    button.textContent = "Run now";
    button.disabled = running;
    button.onclick = attempt(() => request("POST", `/api/system/tasks/${name}/run`));
    const next = next_run_epoch_ms ? `next at ${time(next_run_epoch_ms)}` : "only on request";
    const problem = last_error ? ` (last time: ${last_error})` : "";
    return item(`${name}: ${running ? "running" : next}${problem} `, button);
  });
  get("tasks").replaceChildren(...items);
}

/** Shows why something failed. */
function attempt(action) {
  return async (event) => {
    event.preventDefault();
    get("problem").textContent = "";
    try {
      await action();
    } catch (error) {
      get("problem").textContent = error.message;
    }
  };
}

get("settings").onsubmit = attempt(async () => {
  await request("POST", "/api/system/settings", {
    scope: "plugin",
    plugin_id: PLUGIN,
    key: "millions",
    value: { type: "integer", value: get("millions").valueAsNumber },
  });
  await request("POST", "/api/calculations");
});
get("stop").onclick = attempt(() => request("POST", `/api/system/jobs/${job.id}/stop`));
get("cancel").onclick = attempt(() => request("DELETE", `/api/system/jobs/${job.id}`));
get("restart").onclick = attempt(() => request("POST", "/api/system/restart"));
get("install").onclick = attempt(() => request("POST", "/api/system/update/install"));
get("telemetry").onchange = attempt(() =>
  request("POST", "/api/system/telemetry", { enabled: get("telemetry").checked }),
);

connect(
  {
    host: ({ build }) => {
      const commit = build.git_sha_short === "unknown" ? "" : `, commit ${build.git_sha_short}`;
      get("version").textContent = `Version ${build.version}${commit}`;
    },
    jobs: showJobs,
    activity: showActivity,
    tasks: showTasks,
    settings: showSettings,
    telemetry: showTelemetry,
    update: showUpdate,
    [`${PLUGIN}/latest`]: showLatest,
  },
  (state) => {
    const texts = { live: "Connected", lost: "Connection lost, trying again…" };
    const status = get("connection");
    status.textContent = texts[state] ?? "Connecting…";
    status.className = { live: "ok", lost: "error" }[state] ?? "";
  },
);
