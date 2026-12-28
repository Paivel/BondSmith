import React, { useEffect, useMemo, useRef, useState } from "react";
import { useModalFocusTrap } from "../hooks/useModalFocusTrap";
import {
  nmrFitPseudo2d,
  type KineticsFitResultDto,
  type Study1DTraceDto,
} from "../ipc/client";

export interface KineticsSeriesModalProps {
  readonly open: boolean;
  readonly traces: readonly Study1DTraceDto[];
  readonly onClose: () => void;
  readonly onImportFiles?: () => Promise<void> | void;
  readonly onToast?: (kind: "ok" | "info" | "error", text: string) => void;
}

type TimeUnit = "min" | "s";
type DragWindowTarget = "reactant" | "product";

const SERIES_COLORS: readonly string[] = [
  "#2563eb",
  "#0ea5e9",
  "#10b981",
  "#84cc16",
  "#eab308",
  "#f97316",
  "#ef4444",
  "#a855f7",
  "#ec4899",
  "#6366f1",
];

/** Exact trapezoidal area over `[min(ppmA, ppmB), max(ppmA, ppmB)]` (handles ascending or descending ppm). */
function integrateWindowTrapezoid(
  ppmPoints: readonly number[],
  intensities: readonly number[],
  ppmA: number,
  ppmB: number,
): number {
  const n = Math.min(ppmPoints.length, intensities.length);
  if (n < 2) return 0;
  const lo = Math.min(ppmA, ppmB);
  const hi = Math.max(ppmA, ppmB);
  if (!(hi > lo)) return 0;

  const pts: Array<{ x: number; y: number }> = [];
  for (let i = 0; i < n; i++) {
    const x = ppmPoints[i]!;
    const y = intensities[i]!;
    if (Number.isFinite(x) && Number.isFinite(y) && x >= lo && x <= hi) {
      pts.push({ x, y });
    }
  }
  if (pts.length < 2) return 0;
  pts.sort((a, b) => a.x - b.x);

  let area = 0;
  for (let i = 0; i < pts.length - 1; i++) {
    const dx = pts[i + 1]!.x - pts[i]!.x;
    area += 0.5 * (pts[i]!.y + pts[i + 1]!.y) * dx;
  }
  return Math.max(0, area);
}

function formatHalfLife(tHalfSeconds: number): string {
  if (!Number.isFinite(tHalfSeconds) || tHalfSeconds <= 0) return "—";
  if (tHalfSeconds < 120) return `${tHalfSeconds.toFixed(1)} s`;
  if (tHalfSeconds < 7200) return `${(tHalfSeconds / 60).toFixed(2)} min`;
  return `${(tHalfSeconds / 3600).toFixed(2)} h`;
}

export const KineticsSeriesModal: React.FC<KineticsSeriesModalProps> = ({
  open,
  traces,
  onClose,
  onImportFiles,
  onToast,
}) => {
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);
  useModalFocusTrap(open, dialogRef);

  const [selectedIds, setSelectedIds] = useState<readonly string[]>([]);
  const [timeById, setTimeById] = useState<Readonly<Record<string, number>>>({});
  const [timeUnit, setTimeUnit] = useState<TimeUnit>("min");
  const [autoStep, setAutoStep] = useState<string>("5");

  const [reactantHigh, setReactantHigh] = useState<string>("7.60");
  const [reactantLow, setReactantLow] = useState<string>("7.10");
  const [productHigh, setProductHigh] = useState<string>("4.30");
  const [productLow, setProductLow] = useState<string>("3.80");
  const [dragTarget, setDragTarget] = useState<DragWindowTarget>("reactant");
  const [dragAnchorPpm, setDragAnchorPpm] = useState<number | null>(null);
  const [dragCurrentPpm, setDragCurrentPpm] = useState<number | null>(null);

  const [importing, setImporting] = useState<boolean>(false);
  const [fitting, setFitting] = useState<boolean>(false);
  const [fitError, setFitError] = useState<string | null>(null);
  const [fitResult, setFitResult] = useState<KineticsFitResultDto | null>(null);

  // Sync default selection & timestamps whenever traces change while open
  useEffect(() => {
    if (!open) return;
    setSelectedIds((prev) => {
      const valid = prev.filter((id) => traces.some((t) => t.id === id));
      if (valid.length > 0) return valid;
      return traces.map((t) => t.id);
    });
    setTimeById((prev) => {
      const next: Record<string, number> = { ...prev };
      const step = Number(autoStep) > 0 ? Number(autoStep) : 5;
      traces.forEach((tr, idx) => {
        if (typeof next[tr.id] !== "number" || !Number.isFinite(next[tr.id])) {
          next[tr.id] = idx * step;
        }
      });
      return next;
    });
  }, [open, traces, autoStep]);

  // Initialize sensible default ppm integration windows from loaded traces on open
  useEffect(() => {
    if (!open || traces.length === 0) return;
    const first = traces[0]!;
    if (first.ppm_points.length < 2) return;
    let minPpm = Infinity;
    let maxPpm = -Infinity;
    for (const x of first.ppm_points) {
      if (x < minPpm) minPpm = x;
      if (x > maxPpm) maxPpm = x;
    }
    if (!Number.isFinite(minPpm) || !Number.isFinite(maxPpm) || maxPpm <= minPpm) return;
    const span = maxPpm - minPpm;
    const curRH = Number(reactantHigh);
    const curRL = Number(reactantLow);
    if (!Number.isFinite(curRH) || !Number.isFinite(curRL) || curRH > maxPpm || curRL < minPpm) {
      setReactantHigh((minPpm + span * 0.72).toFixed(2));
      setReactantLow((minPpm + span * 0.60).toFixed(2));
      setProductHigh((minPpm + span * 0.42).toFixed(2));
      setProductLow((minPpm + span * 0.30).toFixed(2));
    }
  }, [open, traces]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent): void => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open, onClose]);

  const orderedSeries = useMemo(() => {
    const chosen = traces.filter((t) => selectedIds.includes(t.id));
    return chosen
      .map((trace, idx) => ({
        trace,
        timeVal: timeById[trace.id] ?? idx * 5,
      }))
      .sort((a, b) => a.timeVal - b.timeVal);
  }, [traces, selectedIds, timeById]);

  const ppmBounds = useMemo(() => {
    let minPpm = Infinity;
    let maxPpm = -Infinity;
    for (const item of orderedSeries) {
      for (const x of item.trace.ppm_points) {
        if (x < minPpm) minPpm = x;
        if (x > maxPpm) maxPpm = x;
      }
    }
    if (!Number.isFinite(minPpm) || !Number.isFinite(maxPpm) || maxPpm <= minPpm) {
      return { left: 10.0, right: 0.0 };
    }
    return { left: maxPpm, right: minPpm };
  }, [orderedSeries]);

  const rHi = Number(reactantHigh);
  const rLo = Number(reactantLow);
  const pHi = Number(productHigh);
  const pLo = Number(productLow);

  const seriesRows = useMemo(() => {
    const unitScale = timeUnit === "min" ? 60 : 1;
    return orderedSeries.map(({ trace, timeVal }) => {
      const rArea =
        Number.isFinite(rHi) && Number.isFinite(rLo)
          ? integrateWindowTrapezoid(trace.ppm_points, trace.intensities, rHi, rLo)
          : 0;
      const pArea =
        Number.isFinite(pHi) && Number.isFinite(pLo)
          ? integrateWindowTrapezoid(trace.ppm_points, trace.intensities, pHi, pLo)
          : 0;
      const tot = rArea + pArea;
      const convPct = tot > 0 ? (100 * pArea) / tot : 0;
      return {
        trace,
        timeVal,
        timeS: timeVal * unitScale,
        reactantArea: rArea,
        productArea: pArea,
        conversionPct: convPct,
      };
    });
  }, [orderedSeries, rHi, rLo, pHi, pLo, timeUnit]);

  if (!open) return null;

  const toggleTrace = (id: string): void => {
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id],
    );
    setFitResult(null);
  };

  const applyAutoSpacing = (): void => {
    const step = Number(autoStep);
    if (!Number.isFinite(step) || step <= 0) return;
    setTimeById((prev) => {
      const next = { ...prev };
      let idx = 0;
      for (const tr of traces) {
        if (selectedIds.includes(tr.id)) {
          next[tr.id] = Number((idx * step).toFixed(3));
          idx += 1;
        }
      }
      return next;
    });
    setFitResult(null);
  };

  const handleImportClick = async (): Promise<void> => {
    if (!onImportFiles || importing) return;
    setImporting(true);
    try {
      await onImportFiles();
    } finally {
      setImporting(false);
    }
  };

  const handleRunFit = async (): Promise<void> => {
    if (seriesRows.length < 2) {
      setFitError("Select at least 2 timepoint spectra to fit reaction kinetics.");
      return;
    }
    setFitting(true);
    setFitError(null);
    try {
      const res = await nmrFitPseudo2d({
        kind: "kinetics",
        times_s: seriesRows.map((r) => r.timeS),
        reactant_areas: seriesRows.map((r) => r.reactantArea),
        product_areas: seriesRows.map((r) => r.productArea),
      });
      if (res.kind !== "kinetics") {
        throw new Error("Backend returned non-kinetics fit result");
      }
      setFitResult(res);
      onToast?.(
        "ok",
        `Fitted kinetics: k = ${res.k_per_s.toExponential(2)} s⁻¹, t½ = ${formatHalfLife(res.t_half_s)}, R² = ${res.r_squared.toFixed(4)}`,
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFitError(msg);
      onToast?.("error", `Kinetics fit failed: ${msg}`);
    } finally {
      setFitting(false);
    }
  };

  // Stacked SVG geometry
  const stackW = 660;
  const stackH = Math.max(190, Math.min(340, 68 + orderedSeries.length * 36));
  const padL = 16;
  const padR = 76;
  const padT = 16;
  const padB = 26;
  const plotW = stackW - padL - padR;
  const plotH = stackH - padT - padB;
  const ppmSpan = Math.max(1e-6, ppmBounds.left - ppmBounds.right);
  const ppmToX = (ppm: number): number => padL + ((ppmBounds.left - ppm) / ppmSpan) * plotW;
  const xToPpm = (clientX: number): number => {
    const svg = svgRef.current;
    if (!svg) return ppmBounds.left;
    const rect = svg.getBoundingClientRect();
    const xSvg = ((clientX - rect.left) / Math.max(1, rect.width)) * stackW;
    const frac = Math.max(0, Math.min(1, (xSvg - padL) / Math.max(1, plotW)));
    return ppmBounds.left - frac * ppmSpan;
  };

  const handleSvgPointerDown = (e: React.PointerEvent<SVGSVGElement>): void => {
    if (orderedSeries.length === 0) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    const p = xToPpm(e.clientX);
    setDragAnchorPpm(p);
    setDragCurrentPpm(p);
  };

  const handleSvgPointerMove = (e: React.PointerEvent<SVGSVGElement>): void => {
    if (dragAnchorPpm === null) return;
    setDragCurrentPpm(xToPpm(e.clientX));
  };

  const handleSvgPointerUp = (e: React.PointerEvent<SVGSVGElement>): void => {
    if (dragAnchorPpm === null) return;
    const endPpm = xToPpm(e.clientX);
    const hi = Math.max(dragAnchorPpm, endPpm);
    const lo = Math.min(dragAnchorPpm, endPpm);
    setDragAnchorPpm(null);
    setDragCurrentPpm(null);
    if (hi - lo < 0.01) return;
    if (dragTarget === "reactant") {
      setReactantHigh(hi.toFixed(2));
      setReactantLow(lo.toFixed(2));
    } else {
      setProductHigh(hi.toFixed(2));
      setProductLow(lo.toFixed(2));
    }
    setFitResult(null);
  };

  // Fit chart geometry
  const chartW = 660;
  const chartH = 195;
  const cPadL = 46;
  const cPadR = 20;
  const cPadT = 16;
  const cPadB = 30;
  const cW = chartW - cPadL - cPadR;
  const cH = chartH - cPadT - cPadB;
  const maxTimeVal = Math.max(1e-6, ...seriesRows.map((r) => r.timeVal));
  const minTimeVal = Math.min(0, ...seriesRows.map((r) => r.timeVal));
  const tSpan = Math.max(1e-6, maxTimeVal - minTimeVal);
  const tToCx = (t: number): number => cPadL + ((t - minTimeVal) / tSpan) * cW;
  const pctToCy = (pct: number): number => cPadT + (1 - Math.max(0, Math.min(100, pct)) / 100) * cH;

  const smoothFitCurves = (() => {
    if (!fitResult) return null;
    const unitScale = timeUnit === "min" ? 60 : 1;
    const k = fitResult.k_per_s;
    const steps = 64;
    const prodPts: string[] = [];
    const reactPts: string[] = [];
    for (let i = 0; i <= steps; i++) {
      const tVal = minTimeVal + (i / steps) * tSpan;
      const tSec = Math.max(0, tVal * unitScale);
      const prodPct = 100 * (1 - Math.exp(-k * tSec));
      const reactPct = 100 * Math.exp(-k * tSec);
      const x = tToCx(tVal).toFixed(1);
      prodPts.push(`${x},${pctToCy(prodPct).toFixed(1)}`);
      reactPts.push(`${x},${pctToCy(reactPct).toFixed(1)}`);
    }
    return { prod: prodPts.join(" "), react: reactPts.join(" ") };
  })();

  const rBandX1 = Number.isFinite(rHi) ? ppmToX(Math.max(rHi, rLo)) : null;
  const rBandX2 = Number.isFinite(rLo) ? ppmToX(Math.min(rHi, rLo)) : null;
  const pBandX1 = Number.isFinite(pHi) ? ppmToX(Math.max(pHi, pLo)) : null;
  const pBandX2 = Number.isFinite(pLo) ? ppmToX(Math.min(pHi, pLo)) : null;

  return (
    <div className="palette-backdrop" onClick={onClose}>
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label="Reaction Kinetics & Stacked 1D NMR Series"
        onClick={(e) => e.stopPropagation()}
        style={{
          width: "min(980px, 95vw)",
          maxHeight: "92vh",
          display: "flex",
          flexDirection: "column",
          gap: 12,
          padding: 18,
          borderRadius: 14,
          background: "var(--bg-panel)",
          border: "1px solid var(--border-strong)",
          boxShadow: "0 20px 60px rgba(0, 0, 0, 0.38)",
          color: "var(--ink-primary)",
          overflow: "hidden",
        }}
      >
        <header style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 12 }}>
          <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
            <strong style={{ fontSize: 15 }}>Stacked 1D Series &amp; Reaction Kinetics</strong>
            <span style={{ fontSize: 11.5, color: "var(--ink-muted)" }}>
              Stack open study 1D NMR timepoints, define Reactant &amp; Product integration windows, and fit 1st-order conversion kinetics.
            </span>
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            {onImportFiles && (
              <button
                type="button"
                className="secondary-btn"
                disabled={importing}
                onClick={() => void handleImportClick()}
              >
                {importing ? "Importing…" : "Import Files…"}
              </button>
            )}
            <button
              type="button"
              className="chrome-icon-btn"
              onClick={onClose}
              aria-label="Close kinetics series modal"
              title="Close (Esc)"
            >
              ×
            </button>
          </div>
        </header>

        <div
          style={{
            display: "grid",
            gridTemplateColumns: "minmax(255px, 300px) minmax(0, 1fr)",
            gap: 14,
            minHeight: 0,
            flex: 1,
            overflow: "hidden",
          }}
        >
          {/* Left column: Series picker + Time stamps */}
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              gap: 10,
              padding: 12,
              borderRadius: 10,
              background: "var(--bg-elevated)",
              border: "1px solid var(--border-subtle)",
              overflowY: "auto",
            }}
          >
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
              <strong style={{ fontSize: 12 }}>Timepoint Spectra ({orderedSeries.length}/{traces.length})</strong>
              <div className="segmented-choice" role="radiogroup" aria-label="Time units">
                {(["min", "s"] as const).map((u) => (
                  <button
                    key={u}
                    type="button"
                    role="radio"
                    aria-checked={timeUnit === u}
                    className={`choice-btn mono ${timeUnit === u ? "is-active" : ""}`}
                    style={{ padding: "2px 7px", fontSize: 10.5 }}
                    onClick={() => {
                      setTimeUnit(u);
                      setFitResult(null);
                    }}
                  >
                    {u}
                  </button>
                ))}
              </div>
            </div>

            <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
              <span style={{ fontSize: 11, color: "var(--ink-muted)" }}>Δt ({timeUnit})</span>
              <input
                type="number"
                step="any"
                min="0.01"
                className="mono-input"
                style={{ width: 64, padding: "3px 6px", fontSize: 11 }}
                value={autoStep}
                onChange={(e) => setAutoStep(e.target.value)}
                aria-label="Auto time step"
              />
              <button
                type="button"
                className="secondary-btn"
                style={{ fontSize: 10.5, padding: "3px 8px" }}
                onClick={applyAutoSpacing}
              >
                Auto-space
              </button>
            </div>

            {traces.length === 0 ? (
              <div style={{ fontSize: 11.5, color: "var(--ink-muted)", padding: "12px 4px" }}>
                No 1D spectra in the open study yet. Click <strong>Import Files…</strong> above or load multiple 1D NMR datasets first.
              </div>
            ) : (
              <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                {traces.map((tr, idx) => {
                  const checked = selectedIds.includes(tr.id);
                  const tVal = timeById[tr.id] ?? idx * 5;
                  return (
                    <div
                      key={tr.id}
                      style={{
                        display: "flex",
                        alignItems: "center",
                        gap: 6,
                        padding: "5px 7px",
                        borderRadius: 7,
                        border: "1px solid var(--border-subtle)",
                        background: checked ? "var(--bg-panel)" : "transparent",
                      }}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        aria-label={`Include ${tr.label}`}
                        onChange={() => toggleTrace(tr.id)}
                      />
                      <span
                        style={{
                          width: 8,
                          height: 8,
                          borderRadius: 999,
                          background: SERIES_COLORS[idx % SERIES_COLORS.length],
                          flexShrink: 0,
                        }}
                      />
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div
                          style={{
                            fontSize: 11.5,
                            fontWeight: 500,
                            overflow: "hidden",
                            textOverflow: "ellipsis",
                            whiteSpace: "nowrap",
                          }}
                          title={`${tr.compound_label} · ${tr.label}`}
                        >
                          {tr.label}
                        </div>
                        <div style={{ fontSize: 10, color: "var(--ink-muted)" }}>
                          {tr.compound_label} · {tr.nucleus}
                        </div>
                      </div>
                      <input
                        type="number"
                        step="any"
                        min="0"
                        className="mono-input"
                        style={{ width: 58, padding: "2px 5px", fontSize: 11 }}
                        aria-label={`Time in ${timeUnit} for ${tr.label}`}
                        value={tVal}
                        onChange={(e) => {
                          const v = Number(e.target.value);
                          if (Number.isFinite(v)) {
                            setTimeById((prev) => ({ ...prev, [tr.id]: v }));
                            setFitResult(null);
                          }
                        }}
                      />
                      <span style={{ fontSize: 10, color: "var(--ink-muted)" }}>{timeUnit}</span>
                    </div>
                  );
                })}
              </div>
            )}

            {/* Integration window controls */}
            <div style={{ borderTop: "1px solid var(--border-subtle)", paddingTop: 10, display: "flex", flexDirection: "column", gap: 8 }}>
              <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
                <strong style={{ fontSize: 11.5 }}>Integration Windows (ppm)</strong>
                <div className="segmented-choice" role="radiogroup" aria-label="Drag target window">
                  <button
                    type="button"
                    role="radio"
                    aria-checked={dragTarget === "reactant"}
                    className={`choice-btn ${dragTarget === "reactant" ? "is-active" : ""}`}
                    style={{ padding: "2px 6px", fontSize: 10 }}
                    onClick={() => setDragTarget("reactant")}
                  >
                    Drag R
                  </button>
                  <button
                    type="button"
                    role="radio"
                    aria-checked={dragTarget === "product"}
                    className={`choice-btn ${dragTarget === "product" ? "is-active" : ""}`}
                    style={{ padding: "2px 6px", fontSize: 10 }}
                    onClick={() => setDragTarget("product")}
                  >
                    Drag P
                  </button>
                </div>
              </div>

              <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                <span style={{ fontSize: 10.5, color: "#ef4444", fontWeight: 600 }}>Reactant [high, low]</span>
                <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                  <input
                    type="number"
                    step="0.05"
                    className="mono-input"
                    style={{ flex: 1, padding: "3px 6px", fontSize: 11 }}
                    value={reactantHigh}
                    onChange={(e) => {
                      setReactantHigh(e.target.value);
                      setFitResult(null);
                    }}
                    aria-label="Reactant window high ppm"
                  />
                  <span style={{ fontSize: 11, color: "var(--ink-muted)" }}>–</span>
                  <input
                    type="number"
                    step="0.05"
                    className="mono-input"
                    style={{ flex: 1, padding: "3px 6px", fontSize: 11 }}
                    value={reactantLow}
                    onChange={(e) => {
                      setReactantLow(e.target.value);
                      setFitResult(null);
                    }}
                    aria-label="Reactant window low ppm"
                  />
                </div>
              </div>

              <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                <span style={{ fontSize: 10.5, color: "#10b981", fontWeight: 600 }}>Product [high, low]</span>
                <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                  <input
                    type="number"
                    step="0.05"
                    className="mono-input"
                    style={{ flex: 1, padding: "3px 6px", fontSize: 11 }}
                    value={productHigh}
                    onChange={(e) => {
                      setProductHigh(e.target.value);
                      setFitResult(null);
                    }}
                    aria-label="Product window high ppm"
                  />
                  <span style={{ fontSize: 11, color: "var(--ink-muted)" }}>–</span>
                  <input
                    type="number"
                    step="0.05"
                    className="mono-input"
                    style={{ flex: 1, padding: "3px 6px", fontSize: 11 }}
                    value={productLow}
                    onChange={(e) => {
                      setProductLow(e.target.value);
                      setFitResult(null);
                    }}
                    aria-label="Product window low ppm"
                  />
                </div>
              </div>

              <button
                type="button"
                className="primary-btn wide"
                disabled={fitting || seriesRows.length < 2}
                onClick={() => void handleRunFit()}
              >
                {fitting ? "Fitting Kinetics…" : "Fit 1st-Order Kinetics"}
              </button>
            </div>
          </div>

          {/* Right column: Interactive Stacked SVG + Fit KPIs & Chart + Area Table */}
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              gap: 10,
              overflowY: "auto",
              paddingRight: 2,
            }}
          >
            {/* Stacked 1D Series Plot */}
            <div
              style={{
                padding: 10,
                borderRadius: 10,
                background: "var(--bg-elevated)",
                border: "1px solid var(--border-subtle)",
              }}
            >
              <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", marginBottom: 6 }}>
                <strong style={{ fontSize: 12 }}>Stacked 1D Series</strong>
                <span style={{ fontSize: 10.5, color: "var(--ink-muted)" }}>
                  Drag horizontally to set {dragTarget === "reactant" ? "Reactant (red)" : "Product (green)"} window
                </span>
              </div>

              <svg
                ref={svgRef}
                viewBox={`0 0 ${stackW} ${stackH}`}
                width="100%"
                height={stackH}
                style={{ display: "block", cursor: "crosshair", userSelect: "none" }}
                onPointerDown={handleSvgPointerDown}
                onPointerMove={handleSvgPointerMove}
                onPointerUp={handleSvgPointerUp}
              >
                {/* Reactant & Product integration bands */}
                {rBandX1 !== null && rBandX2 !== null && (
                  <rect
                    x={Math.min(rBandX1, rBandX2)}
                    y={padT}
                    width={Math.max(1, Math.abs(rBandX2 - rBandX1))}
                    height={plotH}
                    fill="rgba(239, 68, 68, 0.14)"
                    stroke="rgba(239, 68, 68, 0.45)"
                    strokeDasharray="3 2"
                  />
                )}
                {pBandX1 !== null && pBandX2 !== null && (
                  <rect
                    x={Math.min(pBandX1, pBandX2)}
                    y={padT}
                    width={Math.max(1, Math.abs(pBandX2 - pBandX1))}
                    height={plotH}
                    fill="rgba(16, 185, 129, 0.14)"
                    stroke="rgba(16, 185, 129, 0.45)"
                    strokeDasharray="3 2"
                  />
                )}
                {dragAnchorPpm !== null && dragCurrentPpm !== null && (
                  <rect
                    x={Math.min(ppmToX(dragAnchorPpm), ppmToX(dragCurrentPpm))}
                    y={padT}
                    width={Math.max(1, Math.abs(ppmToX(dragCurrentPpm) - ppmToX(dragAnchorPpm)))}
                    height={plotH}
                    fill={dragTarget === "reactant" ? "rgba(239, 68, 68, 0.25)" : "rgba(16, 185, 129, 0.25)"}
                  />
                )}

                {/* Stacked traces */}
                {orderedSeries.map(({ trace, timeVal }, idx) => {
                  const count = Math.max(1, orderedSeries.length);
                  const laneH = plotH / count;
                  const baselineY = padT + (count - idx) * laneH - 4;
                  const maxAmp = Math.max(
                    1e-9,
                    ...trace.intensities.map((v) => (Number.isFinite(v) ? Math.abs(v) : 0)),
                  );
                  const step = Math.max(1, Math.floor(trace.ppm_points.length / 420));
                  const pts: string[] = [];
                  for (let i = 0; i < trace.ppm_points.length; i += step) {
                    const x = ppmToX(trace.ppm_points[i]!);
                    const y = baselineY - (trace.intensities[i]! / maxAmp) * (laneH * 0.78);
                    pts.push(`${x.toFixed(1)},${y.toFixed(1)}`);
                  }
                  const color = SERIES_COLORS[idx % SERIES_COLORS.length]!;
                  return (
                    <g key={trace.id}>
                      <line
                        x1={padL}
                        y1={baselineY}
                        x2={padL + plotW}
                        y2={baselineY}
                        stroke="var(--border-subtle)"
                        strokeWidth="0.6"
                      />
                      <polyline
                        fill="none"
                        stroke={color}
                        strokeWidth="1.25"
                        points={pts.join(" ")}
                      />
                      <text
                        x={padL + plotW + 6}
                        y={baselineY - 2}
                        fontSize="10"
                        fill="var(--ink-muted)"
                        fontFamily="JetBrains Mono, monospace"
                      >
                        t={timeVal} {timeUnit}
                      </text>
                    </g>
                  );
                })}

                {/* X-axis ticks (descending ppm) */}
                {[0, 0.25, 0.5, 0.75, 1].map((f) => {
                  const ppm = ppmBounds.left - f * ppmSpan;
                  const x = padL + f * plotW;
                  return (
                    <g key={f}>
                      <line x1={x} y1={padT + plotH} x2={x} y2={padT + plotH + 4} stroke="var(--ink-muted)" />
                      <text
                        x={x}
                        y={stackH - 6}
                        textAnchor="middle"
                        fontSize="10"
                        fill="var(--ink-muted)"
                        fontFamily="JetBrains Mono, monospace"
                      >
                        {ppm.toFixed(1)}
                      </text>
                    </g>
                  );
                })}
              </svg>
            </div>

            {fitError && (
              <div
                role="alert"
                style={{
                  fontSize: 12,
                  padding: "8px 10px",
                  borderRadius: 8,
                  background: "rgba(220, 38, 38, 0.10)",
                  border: "1px solid rgba(220, 38, 38, 0.32)",
                  color: "#dc2626",
                }}
              >
                {fitError}
              </div>
            )}

            {/* Fit Result KPIs & Overlaid Decay/Growth Chart */}
            {fitResult && (
              <div
                style={{
                  padding: 12,
                  borderRadius: 10,
                  background: "var(--bg-elevated)",
                  border: "1px solid var(--border-subtle)",
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                }}
              >
                <div style={{ display: "grid", gridTemplateColumns: "repeat(4, minmax(0, 1fr))", gap: 8 }}>
                  <div style={{ padding: "8px 10px", borderRadius: 8, background: "var(--bg-panel)", border: "1px solid var(--border-subtle)" }}>
                    <div style={{ fontSize: 10, color: "var(--ink-muted)" }}>Rate Constant k</div>
                    <div className="mono" style={{ fontSize: 13, fontWeight: 700 }}>
                      {fitResult.k_per_s.toExponential(2)} s⁻¹
                    </div>
                    <div className="mono" style={{ fontSize: 10, color: "var(--ink-muted)" }}>
                      {(fitResult.k_per_s * 60).toExponential(2)} min⁻¹
                    </div>
                  </div>
                  <div style={{ padding: "8px 10px", borderRadius: 8, background: "var(--bg-panel)", border: "1px solid var(--border-subtle)" }}>
                    <div style={{ fontSize: 10, color: "var(--ink-muted)" }}>Half-Life t½</div>
                    <div className="mono" style={{ fontSize: 13, fontWeight: 700 }}>
                      {formatHalfLife(fitResult.t_half_s)}
                    </div>
                  </div>
                  <div style={{ padding: "8px 10px", borderRadius: 8, background: "var(--bg-panel)", border: "1px solid var(--border-subtle)" }}>
                    <div style={{ fontSize: 10, color: "var(--ink-muted)" }}>Goodness of Fit R²</div>
                    <div className="mono" style={{ fontSize: 13, fontWeight: 700, color: fitResult.r_squared >= 0.98 ? "#10b981" : "var(--ink-primary)" }}>
                      {fitResult.r_squared.toFixed(4)}
                    </div>
                  </div>
                  <div style={{ padding: "8px 10px", borderRadius: 8, background: "var(--bg-panel)", border: "1px solid var(--border-subtle)" }}>
                    <div style={{ fontSize: 10, color: "var(--ink-muted)" }}>Initial Reactant</div>
                    <div className="mono" style={{ fontSize: 13, fontWeight: 700 }}>
                      {(fitResult.initial_reactant_fraction * 100).toFixed(1)}%
                    </div>
                  </div>
                </div>

                <svg viewBox={`0 0 ${chartW} ${chartH}`} width="100%" height={chartH} style={{ display: "block" }}>
                  {/* Horizontal gridlines */}
                  {[0, 25, 50, 75, 100].map((pct) => {
                    const y = pctToCy(pct);
                    return (
                      <g key={pct}>
                        <line x1={cPadL} y1={y} x2={cPadL + cW} y2={y} stroke="var(--border-subtle)" strokeDasharray="2 3" />
                        <text x={cPadL - 6} y={y + 3} textAnchor="end" fontSize="10" fill="var(--ink-muted)" fontFamily="JetBrains Mono, monospace">
                          {pct}%
                        </text>
                      </g>
                    );
                  })}
                  {/* Fitted curves */}
                  {smoothFitCurves && (
                    <>
                      <polyline fill="none" stroke="#10b981" strokeWidth="2" points={smoothFitCurves.prod} />
                      <polyline fill="none" stroke="#ef4444" strokeWidth="2" strokeDasharray="5 3" points={smoothFitCurves.react} />
                    </>
                  )}
                  {/* Observed points */}
                  {seriesRows.map((row, i) => {
                    const obsProd = fitResult.conversion_pct[i] ?? row.conversionPct;
                    const obsReact = Math.max(0, 100 - obsProd);
                    const cx = tToCx(row.timeVal);
                    return (
                      <g key={row.trace.id}>
                        <circle cx={cx} cy={pctToCy(obsProd)} r={4} fill="#10b981" stroke="var(--bg-panel)" strokeWidth="1.2" />
                        <circle cx={cx} cy={pctToCy(obsReact)} r={3.5} fill="#ef4444" stroke="var(--bg-panel)" strokeWidth="1.2" />
                      </g>
                    );
                  })}
                  {/* X-axis label & legend */}
                  <text x={cPadL + cW / 2} y={chartH - 6} textAnchor="middle" fontSize="10.5" fill="var(--ink-muted)">
                    Time ({timeUnit}) — Green: Product Growth % · Red dashed: Reactant Decay %
                  </text>
                </svg>
              </div>
            )}

            {/* Live Integration Table */}
            {seriesRows.length > 0 && (
              <div
                style={{
                  padding: 10,
                  borderRadius: 10,
                  background: "var(--bg-elevated)",
                  border: "1px solid var(--border-subtle)",
                }}
              >
                <table style={{ width: "100%", borderCollapse: "collapse", fontSize: 11.5 }}>
                  <thead>
                    <tr style={{ color: "var(--ink-muted)", borderBottom: "1px solid var(--border-subtle)", textAlign: "left" }}>
                      <th style={{ padding: "4px 6px" }}>Spectrum</th>
                      <th style={{ padding: "4px 6px" }}>t ({timeUnit})</th>
                      <th style={{ padding: "4px 6px" }}>Reactant Area</th>
                      <th style={{ padding: "4px 6px" }}>Product Area</th>
                      <th style={{ padding: "4px 6px" }}>Conv. %</th>
                    </tr>
                  </thead>
                  <tbody>
                    {seriesRows.map((r) => (
                      <tr key={r.trace.id} style={{ borderBottom: "1px solid var(--border-subtle)" }}>
                        <td style={{ padding: "4px 6px" }}>{r.trace.label}</td>
                        <td className="mono" style={{ padding: "4px 6px" }}>{r.timeVal}</td>
                        <td className="mono" style={{ padding: "4px 6px" }}>{r.reactantArea.toExponential(2)}</td>
                        <td className="mono" style={{ padding: "4px 6px" }}>{r.productArea.toExponential(2)}</td>
                        <td className="mono" style={{ padding: "4px 6px", fontWeight: 600 }}>{r.conversionPct.toFixed(1)}%</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
};
