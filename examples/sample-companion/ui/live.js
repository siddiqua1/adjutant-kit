// Keeps a page up to date. This works with every application that uses the kit.

/**
 * Calls `handlers[topic]` with the newest value of a topic, now and after every change.
 *
 * @param {Record<string, (value: any) => void>} handlers
 * @param {(isConnected: boolean) => void} onConnection
 */
export function connect(handlers, onConnection) {
  let runId;
  const open = () => {
    const source = new EventSource("/api/system/events");
    source.onopen = () => onConnection(true);
    source.onerror = () => {
      onConnection(false);
      // The browser usually tries again on its own.
      if (source.readyState === EventSource.CLOSED) setTimeout(open, 2000);
    };
    source.addEventListener("host", (event) => {
      const host = JSON.parse(event.data);
      // The application was started again, maybe with a new version of this page.
      if (runId && runId !== host.run_id) location.reload();
      runId = host.run_id;
    });
    for (const [topic, handler] of Object.entries(handlers)) {
      source.addEventListener(topic, (event) => handler(JSON.parse(event.data)));
    }
  };
  open();
}

/**
 * Sends a request and returns the answer. Failures have a message for people.
 *
 * @param {string} method
 * @param {string} path
 * @param {unknown} [body]
 */
export async function request(method, path, body) {
  const response = await fetch(path, {
    method,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  const answer = text ? JSON.parse(text) : null;
  if (!response.ok) throw new Error(answer?.error ?? response.statusText);
  return answer;
}
