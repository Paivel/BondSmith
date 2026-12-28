import React, { useCallback, useEffect, useRef, useState } from "react";
import { useModalFocusTrap } from "../hooks/useModalFocusTrap";
import type { ExperimentalStyle } from "../ipc/client";

export interface ExperimentalPreviewModalProps {
  readonly open: boolean;
  readonly initialStyle?: ExperimentalStyle;
  readonly nucleus?: string;
  readonly solvent?: string;
  readonly spectrometerMhz?: number;
  readonly multipletCount?: number;
  readonly onClose: () => void;
  readonly onGenerateText: (style: ExperimentalStyle) => Promise<string>;
  readonly onCopyText: (text: string, style: ExperimentalStyle) => Promise<void> | void;
}

const STYLE_TABS: readonly { readonly id: ExperimentalStyle; readonly label: string; readonly hint: string }[] = [
  { id: "acs", label: "ACS", hint: "J. Org. Chem. / JACS" },
  { id: "nature", label: "Nature", hint: "Nature Chemistry" },
  { id: "rsc", label: "RSC", hint: "Chem. Sci. / OBC" },
];

export const ExperimentalPreviewModal: React.FC<ExperimentalPreviewModalProps> = ({
  open,
  initialStyle = "acs",
  nucleus = "1H",
  solvent = "CDCl3",
  spectrometerMhz,
  multipletCount = 0,
  onClose,
  onGenerateText,
  onCopyText,
}) => {
  const [style, setStyle] = useState<ExperimentalStyle>(initialStyle);
  const [text, setText] = useState<string>("");
  const [loading, setLoading] = useState<boolean>(false);
  const [copying, setCopying] = useState<boolean>(false);
  const [edited, setEdited] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const fetchSeqRef = useRef<number>(0);

  useModalFocusTrap(open, dialogRef);

  const loadForStyle = useCallback(
    async (targetStyle: ExperimentalStyle) => {
      fetchSeqRef.current += 1;
      const seq = fetchSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const generated = await onGenerateText(targetStyle);
        if (seq !== fetchSeqRef.current) return;
        setText(generated);
        setEdited(false);
      } catch (err) {
        if (seq !== fetchSeqRef.current) return;
        setError(err instanceof Error ? err.message : String(err));
      } finally {
        if (seq === fetchSeqRef.current) {
          setLoading(false);
        }
      }
    },
    [onGenerateText],
  );

  useEffect(() => {
    if (!open) return;
    setStyle(initialStyle);
    void loadForStyle(initialStyle);
  }, [open, initialStyle, loadForStyle]);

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

  if (!open) return null;

  const handleSelectStyle = (next: ExperimentalStyle): void => {
    setStyle(next);
    void loadForStyle(next);
  };

  const handleCopy = async (): Promise<void> => {
    if (!text.trim() || copying) return;
    setCopying(true);
    setError(null);
    try {
      await onCopyText(text, style);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setCopying(false);
    }
  };

  const activeTab = STYLE_TABS.find((t) => t.id === style) ?? STYLE_TABS[0]!;

  return (
    <div className="palette-backdrop" onClick={onClose}>
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label="Experimental NMR Text Preview"
        onClick={(e) => e.stopPropagation()}
        style={{
          width: "min(680px, 94vw)",
          maxHeight: "88vh",
          display: "flex",
          flexDirection: "column",
          gap: 12,
          padding: 18,
          borderRadius: 14,
          background: "var(--bg-panel)",
          border: "1px solid var(--border-strong)",
          boxShadow: "0 20px 60px rgba(0, 0, 0, 0.35)",
          color: "var(--ink-primary)",
        }}
      >
        <header style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 12 }}>
          <div style={{ display: "flex", flexDirection: "column", gap: 2 }}>
            <strong style={{ fontSize: 15 }}>Experimental NMR Text Preview</strong>
            <span style={{ fontSize: 11.5, color: "var(--ink-muted)" }}>
              {nucleus}
              {spectrometerMhz ? ` · ${spectrometerMhz.toFixed(0)} MHz` : ""}
              {solvent ? ` · ${solvent}` : ""} · {multipletCount} multiplet{multipletCount === 1 ? "" : "s"}
            </span>
          </div>
          <button
            type="button"
            className="chrome-icon-btn"
            onClick={onClose}
            aria-label="Close experimental preview"
            title="Close (Esc)"
          >
            ×
          </button>
        </header>

        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8, flexWrap: "wrap" }}>
          <div className="segmented-choice" role="tablist" aria-label="Journal style" style={{ minWidth: 220 }}>
            {STYLE_TABS.map((tab) => (
              <button
                key={tab.id}
                type="button"
                role="tab"
                aria-selected={style === tab.id}
                className={`choice-btn ${style === tab.id ? "is-active" : ""}`}
                onClick={() => handleSelectStyle(tab.id)}
                title={tab.hint}
              >
                {tab.label}
              </button>
            ))}
          </div>

          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            <span style={{ fontSize: 11, color: "var(--ink-muted)" }}>
              {activeTab.hint}
            </span>
            {edited && (
              <span
                style={{
                  fontSize: 10.5,
                  padding: "2px 7px",
                  borderRadius: 999,
                  background: "rgba(var(--accent-rgb), 0.14)",
                  color: "var(--accent)",
                  fontWeight: 600,
                }}
              >
                Edited
              </span>
            )}
          </div>
        </div>

        {error && (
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
            {error}
          </div>
        )}

        <label style={{ display: "flex", flexDirection: "column", gap: 6, flex: 1 }}>
          <span style={{ fontSize: 11, color: "var(--ink-muted)" }}>
            Edit freely before copying (changes here do not alter stored multiplets)
          </span>
          <textarea
            aria-label="Editable experimental NMR text"
            value={text}
            disabled={loading}
            onChange={(e) => {
              setText(e.target.value);
              setEdited(true);
            }}
            rows={8}
            placeholder={
              loading
                ? "Generating experimental text…"
                : "No multiplets yet — auto-pick or integrate peaks to draft experimental text."
            }
            style={{
              width: "100%",
              minHeight: 165,
              resize: "vertical",
              padding: "10px 12px",
              borderRadius: 9,
              border: "1px solid var(--border-strong)",
              background: "var(--bg-elevated)",
              color: "var(--ink-primary)",
              fontFamily: '"JetBrains Mono", ui-monospace, SFMono-Regular, monospace',
              fontSize: 12.5,
              lineHeight: 1.55,
              boxSizing: "border-box",
            }}
          />
        </label>

        <footer style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 10, flexWrap: "wrap" }}>
          <span className="mono" style={{ fontSize: 11, color: "var(--ink-muted)" }}>
            {text.length} chars · {text.trim() ? text.trim().split(/\s+/).length : 0} words
          </span>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            <button
              type="button"
              className="secondary-btn"
              disabled={loading}
              onClick={() => void loadForStyle(style)}
            >
              Reset from Multiplets
            </button>
            <button
              type="button"
              className="primary-btn"
              disabled={loading || copying || !text.trim()}
              onClick={() => void handleCopy()}
            >
              {copying ? "Copying…" : "Copy to Clipboard"}
            </button>
          </div>
        </footer>
      </div>
    </div>
  );
};
