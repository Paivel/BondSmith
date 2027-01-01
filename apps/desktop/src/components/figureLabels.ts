/** What a saved figure of the spectrum shows; kept between sessions. */
export interface ViewFigureLabels {
  readonly peakLabels: boolean;
  readonly integrals: boolean;
  readonly axisLabel: boolean;
  readonly insets: boolean;
  readonly reference: boolean;
  readonly onePeakColor: boolean;
  readonly title: boolean;
  readonly info: boolean;
  readonly transparent: boolean;
  /** PNG only: the compound with its spectra goes into the picture. */
  readonly editable: boolean;
}

export const FIGURE_LABELS_KEY = "bondsmith.spectra.figureLabels.v1";
export const FIGURE_LABELS_EVENT = "bondsmith:figure-labels";

export function readFigureLabels(): ViewFigureLabels {
  const base: ViewFigureLabels = {
    peakLabels: true,
    integrals: true,
    axisLabel: true,
    insets: true,
    reference: true,
    onePeakColor: false,
    title: false,
    info: false,
    transparent: false,
    editable: false,
  };
  try {
    const saved = JSON.parse(window.localStorage.getItem(FIGURE_LABELS_KEY) ?? "{}") as Partial<ViewFigureLabels>;
    const pick = (key: keyof ViewFigureLabels): boolean =>
      typeof saved[key] === "boolean" ? saved[key] : base[key];
    return {
      peakLabels: pick("peakLabels"),
      integrals: pick("integrals"),
      axisLabel: pick("axisLabel"),
      insets: pick("insets"),
      reference: pick("reference"),
      onePeakColor: pick("onePeakColor"),
      title: pick("title"),
      info: pick("info"),
      transparent: pick("transparent"),
      editable: pick("editable"),
    };
  } catch {
    return base;
  }
}

/** Takes over the labels of a picture that was opened, also in an inspector that is on screen. */
export function applyFigureLabels(labels: Partial<ViewFigureLabels>): void {
  try {
    window.localStorage.setItem(FIGURE_LABELS_KEY, JSON.stringify({ ...readFigureLabels(), ...labels }));
  } catch {
    return; // Private mode: the labels stay as they are.
  }
  window.dispatchEvent(new Event(FIGURE_LABELS_EVENT));
}
