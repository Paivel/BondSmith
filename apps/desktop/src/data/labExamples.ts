export type LabExampleId =
  | "suzuki_scheme"
  | "paclitaxel_plate"
  | "phenylacetaldehyde_nmr"
  | "ibuprofen_stereo";

export interface LabExampleDescriptor {
  readonly id: LabExampleId;
  readonly title: string;
  readonly categoryTag: string;
  readonly metaTag: string;
  readonly description: string;
  readonly highlights: readonly string[];
  readonly ctaLabel: string;
  readonly featuredHero?: boolean;
}

export const LAB_EXAMPLES: readonly LabExampleDescriptor[] = [
  {
    id: "suzuki_scheme",
    title:
      "Crude Fluorinated Suzuki Reaction (CDCl₃ + EtOAc + Silicone Grease + 7% Regioisomer + 2D HMBC)",
    categoryTag: "Featured Wet-Lab · 1D + 2D HMBC",
    metaTag: "93:7 Regioisomers · 500 MHz · qNMR",
    description:
      "Real-world messy crude reaction mixture of 4-bromoanisole + (4-fluorophenyl)boronic acid with residual EtOAc, CDCl₃, silicone grease (0.07 ppm), 7% minor regioisomer, and 2D ¹H–¹³C HMBC correlation matrix.",
    highlights: [
      "Auto-flagged Fulmer solvent & grease impurities (CDCl₃ 7.26, EtOAc 4.12/2.05/1.26, grease 0.07 ppm) excluded from qNMR integration",
      "7% regioisomer resolved via 2D HMBC long-range cross-peaks and line-shape deconvolution",
      "Full Pd(PPh₃)₄ cross-coupling reaction scheme with live stoichiometry & Structure Check",
    ],
    ctaLabel: "Open Crude Fluorinated Suzuki Study",
    featuredHero: true,
  },
  {
    id: "paclitaxel_plate",
    title: "Paclitaxel ACS 14.4 pt Publication Plate",
    categoryTag: "Draw + Med-Chem + 3D",
    metaTag: "C₄₇H₅₁NO₁₄ · 11 Stereocenters",
    description:
      "Complex polycyclic taxane with 11 stereocenters, zero label collisions, instant 3D conformer generation, and Lipinski/QED + exact isotope readout.",
    highlights: [
      "ACS 14.4 pt publication geometry with zero ink overlaps",
      "Instant 3D conformer preview & stereochemical wedges",
      "Live Lipinski / QED scorecard & high-resolution isotope envelope",
    ],
    ctaLabel: "Open Paclitaxel Plate",
  },
  {
    id: "phenylacetaldehyde_nmr",
    title: "Phenylacetaldehyde ¹H + DEPT-135 Experimental NMR",
    categoryTag: "Spectra + Live Auto-Assign",
    metaTag: "BMRB bmse000427 · Signed DEPT-135",
    description:
      "Experimental BMRB bmse000427 ¹H and phase-edited DEPT-135 spectra with signed CH₂ inversion, shift prediction overlay, and 1-click Hungarian Auto-Assign.",
    highlights: [
      "Authentic experimental ¹H and signed DEPT-135 spectra (inverted CH₂ peak)",
      "Predicted shift overlay aligned to every proton & carbon",
      "1-click Hungarian Auto-Assign directly onto the molecular graph",
    ],
    ctaLabel: "Open Experimental NMR Study",
  },
  {
    id: "ibuprofen_stereo",
    title: "(S)-Ibuprofen Stereocenter & Live Structure Check",
    categoryTag: "Draw + Lint + AI",
    metaTag: "C₁₃H₁₈O₂ · Chiral (S)-Isomer",
    description:
      "Chiral active pharmaceutical ingredient ready for CIP (R/S) wedge inspection, pKa/cLogP/TPSA calculation, and local BYO AI chemistry prompting.",
    highlights: [
      "Explicit (S)-stereocenter ready for wedge & CIP inspection",
      "Instant pKa, cLogP, TPSA & exact mass med-chem readout",
      "Prepared context for BYO AI chemistry assistant prompts",
    ],
    ctaLabel: "Open (S)-Ibuprofen",
  },
];
