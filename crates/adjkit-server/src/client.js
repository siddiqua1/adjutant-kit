// Connects a page with its application. This works with every application that uses the kit.

/**
 * Whether a page gets live values:
 *
 * - `connecting`: not yet, but probably in a moment
 * - `live`: yes
 * - `paused`: no, because nobody looks at the page
 * - `lost`: no, because the application does not answer. The page keeps trying.
 *
 * @typedef {"connecting" | "live" | "paused" | "lost"} ConnectionState
 */

/**
 * Calls `handlers[topic]` with the newest value of a topic, now and after every change.
 *
 * The page is only connected while it is on the screen. Browsers open at most six connections to
 * an application, for all tabs together, so tabs that nobody looks at would block the others. A
 * page that comes back gets the newest values right away.
 *
 * @param {Record<string, (value: any) => void>} handlers
 * @param {(state: ConnectionState) => void} [onState] Called whenever the state changes.
 * @returns {() => void} Ends the connection for good.
 */
export function connect(handlers, onState) {
  /** @type {EventSource | undefined} */
  let source;
  /** @type {ReturnType<typeof setTimeout> | undefined} */
  let retry;
  /** @type {string | undefined} */
  let runId;
  /** @type {ConnectionState | undefined} */
  let state;

  /** @param {ConnectionState} next */
  const change = (next) => {
    if (next === state) return;
    state = next;
    onState?.(next);
  };
  const close = () => {
    clearTimeout(retry);
    source?.close();
  };
  const open = () => {
    const stream = new EventSource("/api/system/events");
    source = stream;
    stream.onopen = () => change("live");
    stream.onerror = () => {
      change("lost");
      // The browser usually tries again on its own.
      if (stream.readyState === EventSource.CLOSED) retry = setTimeout(open, 2000);
    };
    stream.addEventListener("host", (event) => {
      const host = JSON.parse(event.data);
      // The application was started again, maybe with a new version of this page.
      if (runId && runId !== host.run_id) {
        close();
        location.reload();
        return;
      }
      runId = host.run_id;
    });
    for (const [topic, handler] of Object.entries(handlers)) {
      stream.addEventListener(topic, (event) => handler(JSON.parse(event.data)));
    }
  };

  const unwatch = watchScreen((isVisible) => {
    close();
    change(isVisible ? "connecting" : "paused");
    if (isVisible) open();
  });
  return () => {
    unwatch();
    close();
  };
}

/**
 * Asks the application something that takes long, while the page is on the screen. Such a request
 * keeps a connection as well, see {@link connect}.
 *
 * When the page disappears, the signal tells `ask` to give up, and when it comes back, `ask` starts
 * again. So this is only for requests that change nothing.
 *
 * @template T
 * @param {(signal: AbortSignal) => T | Promise<T>} ask
 * @returns {Promise<T>}
 */
export function whileVisible(ask) {
  return new Promise((resolve, reject) => {
    /** @type {AbortController | undefined} */
    let attempt;
    const unwatch = watchScreen((isVisible) => {
      attempt?.abort();
      if (!isVisible) return;
      attempt = new AbortController();
      const { signal } = attempt;
      /** @type {<R>(settle: (result: R) => void) => (result: R) => void} */
      const finish = (settle) => (result) => {
        // There may be a newer attempt already.
        if (signal.aborted) return;
        unwatch();
        settle(result);
      };
      const answer = new Promise((start) => start(ask(signal)));
      answer.then(finish(resolve), finish(reject));
    });
  });
}

/**
 * Sends a request and returns the answer. Failures have a message for people.
 *
 * @param {string} method
 * @param {string} path
 * @param {unknown} [body]
 * @param {AbortSignal} [signal] Ends the request early, for example the one of {@link whileVisible}.
 * @returns {Promise<any>}
 */
export async function request(method, path, body, signal) {
  const response = await fetch(path, {
    method,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
  });
  const text = await response.text();
  const answer = text ? JSON.parse(text) : null;
  if (!response.ok) throw new Error(answer?.error ?? response.statusText);
  return answer;
}

/**
 * Calls `onChange` now, and whenever the page appears on the screen or disappears from it.
 *
 * @param {(isVisible: boolean) => void} onChange
 * @returns {() => void} Stops watching.
 */
function watchScreen(onChange) {
  /** @type {boolean | undefined} */
  let isVisible;
  /** @param {boolean} next */
  const change = (next) => {
    if (next === isVisible) return;
    isVisible = next;
    onChange(next);
  };
  const look = () => change(document.visibilityState === "visible");
  const leave = () => change(false);

  document.addEventListener("visibilitychange", look);
  // Browsers keep pages for the way back, but only if they have no connection.
  addEventListener("pagehide", leave);
  addEventListener("pageshow", look);
  look();
  return () => {
    document.removeEventListener("visibilitychange", look);
    removeEventListener("pagehide", leave);
    removeEventListener("pageshow", look);
  };
}
