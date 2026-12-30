/**
 * Downloads the engine (13 MB) for browsers with visible progress. A stalled or broken download is
 * retried; without the engine nothing opens, so a final failure is shown instead of an empty app.
 */
const ATTEMPTS = 4;
/** Give up on an attempt when no data has arrived for this long. */
const STALL_MS = 15_000;
/** Fallback expected engine size when the server omits Content-Length. */
export const FALLBACK_ENGINE_BYTES = 13.6e6;

/** Checks the 4-byte WebAssembly binary magic header (`\0asm`). */
export function hasWasmMagic(bytes: Uint8Array): boolean {
  return bytes.length >= 4 && bytes[0] === 0 && bytes[1] === 0x61 && bytes[2] === 0x73 && bytes[3] === 0x6d;
}

/** Throws if `bytes` is not a valid WebAssembly module (e.g. HTML error page or truncated payload). */
export function assertWasmMagic(bytes: Uint8Array): Uint8Array {
  if (!hasWasmMagic(bytes)) {
    throw new Error("the server did not send the engine file");
  }
  return bytes;
}

/** Parses a positive numeric `Content-Length` header value, or returns `null` if unavailable/invalid. */
export function parseContentLength(headers?: Pick<Headers, "get"> | null): number | null {
  const raw = headers?.get("content-length");
  if (!raw) return null;
  const parsed = Number(raw.trim());
  return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
}

/** Computes download progress fraction in `[0, 1]`, preferring server `Content-Length` over fallback size. */
export function computeDownloadFraction(loadedBytes: number, totalBytes: number | null): number {
  const denom = totalBytes !== null && totalBytes > 0 ? totalBytes : FALLBACK_ENGINE_BYTES;
  if (!Number.isFinite(loadedBytes) || loadedBytes <= 0) return 0;
  return Math.min(1, loadedBytes / denom);
}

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

async function fetchOnce(
  url: string,
  onBytes: (loaded: number, totalBytes: number | null) => void,
): Promise<Uint8Array> {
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
    const totalBytes = parseContentLength(res.headers);
    if (!res.body) {
      const bytes = new Uint8Array(await res.arrayBuffer());
      onBytes(bytes.length, totalBytes);
      return assertWasmMagic(bytes);
    }
    const reader = res.body.getReader();
    const chunks: Uint8Array[] = [];
    let loaded = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      alive();
      chunks.push(value);
      loaded += value.length;
      onBytes(loaded, totalBytes);
    }
    const bytes = new Uint8Array(loaded);
    let at = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, at);
      at += chunk.length;
    }
    // "\0asm": anything else is an error page or a cut-off file.
    return assertWasmMagic(bytes);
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
      const bytes = await fetchOnce(url, (loaded, totalBytes) => {
        const mb = loaded / 1e6;
        const suffix = totalBytes !== null ? ` / ${(totalBytes / 1e6).toFixed(1)} MB` : " MB";
        card.update(`${label}… ${mb.toFixed(1)}${suffix}`, computeDownloadFraction(loaded, totalBytes));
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
