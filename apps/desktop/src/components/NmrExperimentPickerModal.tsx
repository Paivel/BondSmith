import React, { useEffect, useMemo, useState } from "react";
import type { DiscoveredNmrExperimentDto } from "../ipc/client";

export interface NmrExperimentPickerModalProps {
  readonly open: boolean;
  readonly sourcePath: string;
  readonly experiments: readonly DiscoveredNmrExperimentDto[];
  readonly busy?: boolean;
  readonly onClose: () => void;
  readonly onConfirm: (selectedIds: readonly string[]) => void;
}

export const NmrExperimentPickerModal: React.FC<NmrExperimentPickerModalProps> = ({
  open,
  sourcePath,
  experiments,
  busy = false,
  onClose,
  onConfirm,
}) => {
  const [selectedIds, setSelectedIds] = useState<ReadonlySet<string>>(() => new Set());

  useEffect(() => {
    if (open) {
      setSelectedIds(new Set(experiments.map((e) => e.id)));
    }
  }, [open, experiments]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent): void => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, onClose]);

  const counts = useMemo(() => {
    let n1d = 0;
    let n2d = 0;
    for (const exp of experiments) {
      if (exp.dimension === "2d") n2d += 1;
      else n1d += 1;
    }
    return { n1d, n2d };
  }, [experiments]);

  if (!open) return null;

  const toggleOne = (id: string): void => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const selectAll = (): void => setSelectedIds(new Set(experiments.map((e) => e.id)));
  const select1DOnly = (): void =>
    setSelectedIds(new Set(experiments.filter((e) => e.dimension === "1d").map((e) => e.id)));
  const select2DOnly = (): void =>
    setSelectedIds(new Set(experiments.filter((e) => e.dimension === "2d").map((e) => e.id)));
  const clearAll = (): void => setSelectedIds(new Set());

  const selectedList = experiments.filter((e) => selectedIds.has(e.id)).map((e) => e.id);
  const shortSource = sourcePath.split(/[\\/]/).filter(Boolean).slice(-2).join("/") || sourcePath;

  return (
    <div
      className="modal-backdrop nmr-picker-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Select NMR experiments to open"
      onClick={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
    >
      <div className="nmr-picker-modal">
        <div className="nmr-picker-head">
          <div>
            <strong>Select NMR Experiments</strong>
            <div className="nmr-picker-sub mono" title={sourcePath}>
              {shortSource} · {experiments.length} detected ({counts.n1d} 1D, {counts.n2d} 2D)
            </div>
          </div>
          <button
            type="button"
            className="spectra-display-close"
            aria-label="Close experiment picker"
            disabled={busy}
            onClick={onClose}
          >
            ×
          </button>
        </div>

        <div className="nmr-picker-quickbar">
          <button type="button" className="secondary-btn" onClick={selectAll} disabled={busy}>
            Select All ({experiments.length})
          </button>
          <button
            type="button"
            className="secondary-btn"
            onClick={select1DOnly}
            disabled={busy || counts.n1d === 0}
          >
            1D Only ({counts.n1d})
          </button>
          <button
            type="button"
            className="secondary-btn"
            onClick={select2DOnly}
            disabled={busy || counts.n2d === 0}
          >
            2D Only ({counts.n2d})
          </button>
          <button
            type="button"
            className="secondary-btn"
            onClick={clearAll}
            disabled={busy || selectedList.length === 0}
          >
            Clear
          </button>
        </div>

        <div className="nmr-picker-list" role="list">
          {experiments.map((exp) => {
            const checked = selectedIds.has(exp.id);
            const is2d = exp.dimension === "2d";
            const folderExpno = [exp.folder_name, exp.expno].filter(Boolean).join(" / ") || exp.label || exp.id;
            const kindLabel = exp.experiment || exp.nucleus || (is2d ? "2D" : "1D");
            const metaParts: string[] = [];
            if (exp.spectrometer_mhz != null && Number.isFinite(exp.spectrometer_mhz) && exp.spectrometer_mhz > 0) {
              metaParts.push(`${exp.spectrometer_mhz.toFixed(1)} MHz`);
            }
            if (exp.solvent) metaParts.push(exp.solvent);
            if (exp.pulprog) metaParts.push(exp.pulprog);

            return (
              <label
                key={exp.id}
                role="listitem"
                className={`nmr-picker-row ${checked ? "is-selected" : ""}`}
              >
                <input
                  type="checkbox"
                  checked={checked}
                  disabled={busy}
                  onChange={() => toggleOne(exp.id)}
                />
                <span className={`nmr-dim-badge ${is2d ? "is-2d" : "is-1d"}`}>
                  {is2d ? "2D" : "1D"}
                </span>
                <span className="nmr-picker-exp mono">{folderExpno}</span>
                <span className="nmr-picker-kind">{kindLabel}</span>
                <span className="nmr-picker-title" title={exp.title || exp.path}>
                  {exp.title || exp.label || ""}
                </span>
                <span className="nmr-picker-meta mono">{metaParts.join(" · ")}</span>
              </label>
            );
          })}
        </div>

        <div className="nmr-picker-foot">
          <button type="button" className="secondary-btn" onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button
            type="button"
            className="primary-btn"
            disabled={busy || selectedList.length === 0}
            onClick={() => onConfirm(selectedList)}
          >
            {busy
              ? "Opening…"
              : `Open Selected (${selectedList.length})`}
          </button>
        </div>
      </div>
    </div>
  );
};

export default NmrExperimentPickerModal;
