/**
 * Pure frontend helpers for NMR canvas export scaling, height-lock cache keys,
 * inset tool state, TopSpin cropped-1r viewport preservation, multi-file leave flow,
 * overlay trace scoping, and multiplet selection pruning.
 */

export const MAX_PNG_EXPORT_PIXELS = 16_000_000;

export interface PngExportDimensions {
  readonly scale: number;
  readonly bitmapWidth: number;
  readonly bitmapHeight: number;
}

/**
 * Caps PNG export scale so `bitmapWidth * bitmapHeight <= maxPixels` (default 16M px),
 * preventing Safari/WebKit canvas memory failures on high-resolution displays.
 */
export function computePngExportDimensions(
  width: number,
  height: number,
  desiredScale = 4,
  maxPixels = MAX_PNG_EXPORT_PIXELS,
): PngExportDimensions {
  const safeW = Math.max(1, Number.isFinite(width) ? width : 1);
  const safeH = Math.max(1, Number.isFinite(height) ? height : 1);
  const safeDesired = Math.max(0.25, Number.isFinite(desiredScale) ? desiredScale : 1);
  const safeMaxPixels = Math.max(1, Number.isFinite(maxPixels) ? maxPixels : MAX_PNG_EXPORT_PIXELS);
  const area = safeW * safeH;
  const scale = Math.max(0.25, Math.min(safeDesired, Math.sqrt(safeMaxPixels / area)));
  const bitmapWidth = Math.max(1, Math.floor(safeW * scale));
  const bitmapHeight = Math.max(1, Math.floor(safeH * scale));
  return { scale, bitmapWidth, bitmapHeight };
}

export interface InsetDisarmState {
  readonly boxZoomActive: boolean;
  readonly integrateActive: boolean;
  readonly manualRefActive: boolean;
  readonly activeHud: string;
  readonly manualPeakMode: boolean;
  readonly pivotPickMode: boolean;
  readonly assignMode: boolean;
}

/** Returns true when another tool or mode is active so `insetArmed` should disarm. */
export function shouldDisarmInset(state: InsetDisarmState): boolean {
  return (
    state.boxZoomActive ||
    state.integrateActive ||
    state.manualRefActive ||
    state.activeHud !== "none" ||
    state.manualPeakMode ||
    state.pivotPickMode ||
    state.assignMode
  );
}

export interface HeightLockRecipeFields {
  readonly recipeVersion: number;
  readonly topspinShown?: boolean;
  readonly fullPpmLeft: number;
  readonly fullPpmRight: number;
  readonly ph0Deg: number;
  readonly ph1Deg: number;
  readonly arplsEnabled: boolean;
  readonly arplsLog10Lambda: number;
  readonly solventRefPpm: number | null;
}

/**
 * Cache key for fixed-height pan/zoom mode. Includes live phase, baseline, and solvent-ref
 * fields so fixed-height scaling updates immediately after processing or referencing edits.
 */
export function buildHeightLockRecipeKey(s: HeightLockRecipeFields): string {
  return [
    s.recipeVersion,
    s.topspinShown ?? false,
    s.fullPpmLeft,
    s.fullPpmRight,
    s.ph0Deg,
    s.ph1Deg,
    s.arplsEnabled,
    s.arplsLog10Lambda,
    s.solventRefPpm ?? "",
  ].join("|");
}

export interface ViewportBounds {
  readonly ppmLeft: number;
  readonly ppmRight: number;
}

/**
 * Computes the next 1D viewport when switching between TopSpin `1r` and reprocessed FID.
 * Mirrors the backend's cropped-`1r` guard (`|loadedSwPpm / beforeSwPpm - 1| > 0.005`),
 * skipping left-edge shift when the sweep width changed and falling back to full view
 * whenever the resulting window collapses (`nextLeft <= nextRight`).
 */
export function computeTopspinViewport(
  before: {
    readonly ppmLeft: number;
    readonly ppmRight: number;
    readonly fullPpmLeft: number;
    readonly fullPpmRight: number;
  },
  loaded: {
    readonly ppm_left: number;
    readonly ppm_right: number;
  },
): ViewportBounds {
  const wasFull = before.ppmLeft >= before.fullPpmLeft && before.ppmRight <= before.fullPpmRight;
  if (wasFull) {
    return { ppmLeft: loaded.ppm_left, ppmRight: loaded.ppm_right };
  }
  const beforeSwPpm = Math.max(1e-6, Math.abs(before.fullPpmLeft - before.fullPpmRight));
  const loadedSwPpm = Math.abs(loaded.ppm_left - loaded.ppm_right);
  const cropped = Math.abs(loadedSwPpm / beforeSwPpm - 1.0) > 0.005;
  const shift = cropped ? 0 : loaded.ppm_left - before.fullPpmLeft;
  const nextLeft = Math.min(loaded.ppm_left, before.ppmLeft + shift);
  const nextRight = Math.max(loaded.ppm_right, before.ppmRight + shift);
  if (!Number.isFinite(nextLeft) || !Number.isFinite(nextRight) || nextLeft <= nextRight) {
    return { ppmLeft: loaded.ppm_left, ppmRight: loaded.ppm_right };
  }
  return { ppmLeft: nextLeft, ppmRight: nextRight };
}

export interface OpenStudyFileStatus {
  readonly id: number;
  readonly active: boolean;
  readonly dirty: boolean;
}

export type MultiFileLeaveStep =
  | { readonly proceed: true; readonly discardedFileIds: readonly number[] }
  | { readonly proceed: false; readonly nextFileId: number; readonly discardedFileIds: readonly number[] };

/**
 * Pure state-machine step for multi-file `close` / `hub` leave confirmation.
 * Tracks files whose edits the user explicitly discarded so clicking "Discard" on File A
 * advances to prompt for dirty File B instead of silently destroying File B's edits,
 * and clicking "Save" on File B does not re-prompt for already-discarded File A.
 */
export function planMultiFileLeaveStep(
  files: readonly OpenStudyFileStatus[],
  discardedFileIds: readonly number[],
  action: "discard" | "save",
  activeFileIdOverride?: number | null,
): MultiFileLeaveStep {
  const nextDiscarded = [...discardedFileIds];
  if (action === "discard") {
    const activeId = activeFileIdOverride ?? files.find((f) => f.active)?.id;
    if (activeId !== undefined && activeId !== null && !nextDiscarded.includes(activeId)) {
      nextDiscarded.push(activeId);
    }
  }
  const discardedSet = new Set(nextDiscarded);
  const nextDirty = files.find((f) => f.dirty && !discardedSet.has(f.id));
  if (nextDirty) {
    return { proceed: false, nextFileId: nextDirty.id, discardedFileIds: nextDiscarded };
  }
  return { proceed: true, discardedFileIds: nextDiscarded };
}

/**
 * Counts remaining dirty files (excluding the currently active file and already-discarded files)
 * so the leave modal can warn the user when more unsaved files will be prompted next.
 */
export function countOtherPendingDirtyFiles(
  files: readonly OpenStudyFileStatus[],
  discardedFileIds: readonly number[],
): number {
  const discardedSet = new Set(discardedFileIds);
  return files.filter((f) => f.dirty && !f.active && !discardedSet.has(f.id)).length;
}

/**
 * Builds a file-scoped overlay trace key `${fileId}::${compound_id}::${spectrum_id}` so
 * locked overlay traces from different open study files never collide on matching IDs.
 */
export function buildScopedOverlayTraceId(
  fileId: number | null | undefined,
  tr: { readonly id: string; readonly compound_id: string; readonly spectrum_id?: string | null },
): string {
  const scope = fileId !== undefined && fileId !== null ? String(fileId) : "study";
  const specId = tr.spectrum_id ?? tr.id;
  return `${scope}::${tr.compound_id}::${specId}`;
}

/** Prunes deleted IDs from `selectedIds`, returning the original reference if unchanged. */
export function pruneSelectedMultipletIds(
  selectedIds: readonly string[],
  multiplets: readonly { readonly id: string }[],
): readonly string[] {
  if (selectedIds.length === 0) return selectedIds;
  const valid = new Set(multiplets.map((m) => m.id));
  const next = selectedIds.filter((id) => valid.has(id));
  return next.length === selectedIds.length ? selectedIds : next;
}

/** Counts how many of `requestedIds` were actually present before and absent after deletion. */
export function countRemovedMultiplets(
  requestedIds: readonly string[],
  beforeMultiplets: readonly { readonly id: string }[],
  afterMultiplets: readonly { readonly id: string }[],
): number {
  const beforeIds = new Set(beforeMultiplets.map((m) => m.id));
  const afterIds = new Set(afterMultiplets.map((m) => m.id));
  const uniqueRequested = new Set(requestedIds);
  let removed = 0;
  for (const id of uniqueRequested) {
    if (beforeIds.has(id) && !afterIds.has(id)) removed += 1;
  }
  return removed;
}
