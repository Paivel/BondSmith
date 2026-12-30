/**
 * Downloads the engine (13 MB) for browsers with visible progress. A stalled or broken download is
 * retried; without the engine nothing opens, so a final failure is shown instead of an empty app.
 */
const ATTEMPTS = 4;
/** Give up on an attempt when no data has arrived for this long. */
const STALL_MS = 15_000;

function progressCard(): { update: (text: string, done?: number) => void; fail: (text: string) => void; remove: () => void } {
  // Outside a page (tests) there is nothing to draw on.
  if (typeof HTMLElement === "undefined") {
    return { update: () => undefined, fail: () => undefined, remove: () => undefined };
  }
  let card: HTMLDivElement | null = null;
  const text = document.createElement("div");
  const bar = document.createElement("div");
  const fill = document.createElement("div");
  // Shown only when loading takes a noticeable time.
  const timer = window.setTimeout(show, 400);
  function show(): void {
    if (card) return;
    card = document.createElement("div");
    card.setAttribute("role", "status");
    card.style.cssText =
      "position:fixed;left:50%;top:50%;transform:translate(-50%,-50%);z-index:9999;width:min(340px,90vw);padding:16px 18px;border-radius:12px;background:#fff;color:#111827;border:1px solid #d1d5db;box-shadow:0 12px 40px rgba(0,0,0,.18);font:14px/1.45 Inter,system-ui,sans-serif";
    bar.style.cssText = "height:6px;margin-top:10px;border-radius:3px;background:#e5e7eb;overflow:hidden";
    fill.style.cssText = "height:100%;width:0;background:#c81e2f";
    bar.append(fill);
    card.append(text, bar);
    document.body.append(card);
  }
  return {
    update(message, done = 0) {
      text.textContent = message;
      fill.style.width = `${Math.round(done * 100)}%`;
    },
    fail(message) {
      window.clearTimeout(timer);
      show();
      text.textContent = message;
      const retry = document.createElement("button");
      retry.textContent = "Reload";
      retry.style.cssText =
        "margin-top:12px;padding:8px 14px;border:0;border-radius:8px;background:#c81e2f;color:#fff;font:inherit;cursor:pointer";
      retry.onclick = () => window.location.reload();
      bar.replaceWith(retry);
    },
    remove() {
      window.clearTimeout(timer);
      card?.remove();
    },
  };
}

async function fetchOnce(url: string, onBytes: (loaded: number) => void): Promise<Uint8Array> {
  const abort = new AbortController();
  let stall: ReturnType<typeof setTimeout> | undefined;
  const alive = (): void => {
    clearTimeout(stall);
    stall = setTimeout(() => abort.abort(new Error("the download stalled")), STALL_MS);
  };
  alive();
  try {
    const res = await fetch(url, { signal: abort.signal });
    if (!res.ok) throw new Error(`the server answered ${res.status}`);
    if (!res.body) return new Uint8Array(await res.arrayBuffer());
    const reader = res.body.getReader();
    const chunks: Uint8Array[] = [];
    let loaded = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      alive();
      chunks.push(value);
      loaded += value.length;
      onBytes(loaded);
    }
    const bytes = new Uint8Array(loaded);
    let at = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, at);
      at += chunk.length;
    }
    // "\0asm": anything else is an error page or a cut-off file.
    if (bytes[0] !== 0 || bytes[1] !== 0x61 || bytes[2] !== 0x73 || bytes[3] !== 0x6d) {
      throw new Error("the server did not send the engine file");
    }
    return bytes;
  } finally {
    clearTimeout(stall);
  }
}

/** Runs `start` with the downloaded engine, retrying the whole step when it fails. */
export async function downloadEngine<T>(url: string, start: (bytes: Uint8Array) => Promise<T>): Promise<T> {
  const card = progressCard();
  for (let attempt = 1; ; attempt++) {
    const label = attempt === 1 ? "Loading the engine" : `Loading the engine, attempt ${attempt} of ${ATTEMPTS}`;
    card.update(`${label}…`);
    try {
      const bytes = await fetchOnce(url, (loaded) => {
        const mb = loaded / 1e6;
        card.update(`${label}… ${mb.toFixed(1)} MB`, Math.min(1, mb / 13.6));
      });
      card.update("Starting the engine…", 1);
      const result = await start(bytes);
      card.remove();
      return result;
    } catch (err) {
      const reason = err instanceof Error ? err.message : String(err);
      if (attempt >= ATTEMPTS) {
        card.fail(`The engine could not be loaded, so files cannot be opened. Reason: ${reason}.`);
        throw err;
      }
      card.update(`${reason}. Trying again…`);
      await new Promise((resolve) => setTimeout(resolve, 800 * attempt));
    }
  }
}
