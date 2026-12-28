<div align="center">
  <img src="assets/media/bondsmith-icon.svg" alt="BondSmith" width="88" height="88" />
  <h1>BondSmith</h1>
  <p><strong>Chemical drawing, 1D/2D NMR, offline precedent lookup, and live AI in one open-source desktop app.</strong><br/>
  Start from the Home Task Hub across five dedicated workspaces — Draw, Spectra, Assign, Open Lookup, and AI — and export publication-ready Supporting Information. Works offline on macOS, Windows, Linux, and WebAssembly.</p>

  <p>
    <a href="https://jameshyojaelee.github.io/BondSmith/app/"><img src="assets/badges/btn-web.svg" alt="Launch Web App" height="46" /></a>&nbsp;
    <a href="https://jameshyojaelee.github.io/BondSmith/download/#macos"><img src="assets/badges/btn-macos.svg" alt="Download for macOS" height="46" /></a>&nbsp;
    <a href="https://jameshyojaelee.github.io/BondSmith/download/#windows"><img src="assets/badges/btn-windows.svg" alt="Download for Windows" height="46" /></a>&nbsp;
    <a href="https://jameshyojaelee.github.io/BondSmith/download/#linux"><img src="assets/badges/btn-linux.svg" alt="Download for Linux" height="46" /></a>&nbsp;
    <a href="#build-from-source"><img src="assets/badges/btn-source.svg" alt="Build from Source" height="46" /></a>
  </p>

  <picture>
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/media/bondsmith-commercial-poster.png" />
    <img src="assets/media/bondsmith-commercial.webp" alt="BondSmith v1.3.3 demo: Home Task Hub, ACS/RSC/Nature chemical drawing, 648,553-record offline Open Lookup, 1D/2D NMR, live-thinking AI copilot, and 90-second JACS Supporting Information" width="100%" />
  </picture>

  <p>
    <img src="https://img.shields.io/badge/license-MIT-c81e32?style=flat-square&labelColor=111318" alt="License: MIT" />
    <img src="https://img.shields.io/badge/copyleft-0%25%20GPL%2FLGPL%2FODbL-272c36?style=flat-square&labelColor=111318" alt="No GPL, LGPL, or ODbL code" />
    <img src="https://img.shields.io/badge/v1.3.3-NMR%20%2B%20Open%20Lookup%20%2B%20Live%20AI-c81e32?style=flat-square&labelColor=111318" alt="Version 1.3.3" />
  </p>
  <p>
    <sub><a href="https://jameshyojaelee.github.io/BondSmith/guide/">Guide book</a> · <a href="https://jameshyojaelee.github.io/BondSmith/download/">All downloads</a> · <a href="https://github.com/jameshyojaelee/BondSmith/releases">Releases</a> · <a href="https://openscienceinfra.com">Open Science Infra</a></sub>
  </p>
</div>

## Drawing

- Use familiar hover shortcuts to draw structures, reaction schemes, organometallics, polymers, and Markush groups.
- Type a compound name or CAS number to get a structure. The offline library has 1,087 compounds and also parses systematic names.
- Apply ACS, RSC, Wiley, Nature, or slide styles.
- Build peptides and oligonucleotides from HELM, draw TLC plates, fill in stoichiometry tables, and generate 3D conformers.

## NMR and mass spectrometry

- Open raw spectra without vendor software, and process them with TopSpin-style commands if you already know them.
- Phase, baseline-correct, integrate, stack, and deconvolve 1D spectra. HSQC, HMBC, COSY, NOESY, ROESY, TOCSY, and DOSY open as 2D contour plots, including non-uniform sampling (`IST-S`).
- Predict ¹H and ¹³C shifts, assign peaks automatically, overlay BMRB experimental reference NMR spectra, and rank candidate regioisomers or diastereomers against your data (25-gate RDKit CASE + DFT-GIAO DP4+).
- Flag Fulmer (2010) solvent impurities and calculate qNMR purity.
- Stream `.mzML` LC-MS/HRMS files, simulate isotope patterns, run small-molecule chiral HPLC `%ee` (racemate-verified) and 3D PDA homogeneity checks, and screen covalent adducts.

## Open Lookup (offline reaction, patent & reference NMR)

- Search proven flask-scale reaction conditions (separated from nanomole HTE screens and quarantined prophetic patent claims), DOCDB patent novelty, and BMRB experimental `¹H`/`¹³C` reference NMR from a dedicated **Lookup (`⌘4`)** workspace.
- Enforces an always-visible **Privacy Shield**: `StrictOffline (0 B egress)` by default (hard-locked when `BONDSMITH_ZERO_EGRESS=1`), opt-in **`k-Anon [0..4] + Blur`** (sends only a 4-char InChIKey prefix to EMBL-EBI ChEMBL and filters locally, or blurred reaction classes to OpenAlex), or opt-in **`Online (PubChem · OpenAlex)`** to query PubChem (`~120M+` compounds), EMBL-EBI ChEMBL (`~2.5M` bioactives), OpenAlex (`~250M+` papers), and ChemRxiv preprints live over a hardcoded HTTPS allowlist with zero CAS RNs.
- Send clustered conditions directly to the Stoichiometry table, overlay reference spectra directly onto your active FID, or export peer-verified reactions to Open Reaction Database (ORD v0.3) JSON.
- Install the optional **648,553-record Bench Pack** (`bondsmith-lookup-bench-pack-v1.3.tar.zst`, `49.95 MiB`, covering USPTO CC0, ORD, ChEMBL, SureChEMBL, BMRB, and OpenAlex) from [Releases](https://github.com/jameshyojaelee/BondSmith/releases) into `~/OSI-Vault/BondSmith/lookup-pack/`.

## File formats

| Type | Supported |
| :--- | :--- |
| Structures (read and write) | `.cdx`, `.cdxml`, `.mol` (V2000 and V3000), `.sdf`, `.chem`, `.chemz` |
| NMR | Bruker 1D/2D, Varian/Agilent 1D/2D, JEOL `.jdf`, Magritek Spinsolve, NMRPipe 2D, JCAMP-DX, CSV/TSV |
| Mass spectrometry | `.mzML` |
| Figures | SVG, PDF, 600-DPI PNG, LaTeX `chemfig`, TikZ |
| Manuscript | Supporting Information PDF, experimental section `.docx`, NMReData v2.0 `.sdf` |

SVG, PDF, and PNG figures carry an embedded copy of the drawing, so BondSmith can reopen them for editing. The native `.chem` format is a folder of plain files that works well with Git.

## Testing

All 6,589 PubChem test molecules pass the structure checks and lay out with no overlapping ink. For NMR, 45 public Bruker 1D datasets from BMRB match `nmrglue` and the TopSpin-processed spectra. A separate set of 500 difficult synthetic FIDs has one failure.

<p align="center">
  <img src="assets/media/verification-benchmarks.png" alt="BondSmith validation benchmarks: 6,589 PubChem structure checks, 45 BMRB Bruker 1D NMR datasets, and layout/DSP latency" width="100%" />
</p>

## AI and automation

AI is optional and runs in either its own dedicated **AI (`⌘5`)** workspace or a side drawer (`⇧⌘I`) alongside Draw and Spectra. It streams live thinking and tool execution in real time across Claude Code CLI, Codex CLI, Gemini CLI, Ollama, Anthropic, OpenAI-compatible, and Gemini APIs — with 1-click CLI sign-in detection and `/compact` Chemistry Handoff Capsules to switch models mid-study without losing pinned structure or NMR context. It also bundles an MCP server with 28 local tools confined to `--workspace-root`. If you connect a cloud model, it receives the results of the tools it calls.

```json
{
  "mcpServers": {
    "bondsmith": {
      "command": "/Applications/BondSmith.app/Contents/MacOS/bondsmith-mcp",
      "args": ["--workspace-root", "/path/to/your/lab-data"]
    }
  }
}
```

On Windows the server is `%LOCALAPPDATA%\BondSmith\bondsmith-mcp.exe`. With the Linux `.deb` it is `/usr/bin/bondsmith-mcp`. For the AppImage, run the app itself with `--mcp`. The [developer page](https://jameshyojaelee.github.io/BondSmith/developers/) covers the CLI, macros, and WebAssembly build.

## Build from source

You need Rust 1.96 or later, Node 22+, and pnpm 10+, plus these system packages:

- macOS: `xcode-select --install`
- Debian/Ubuntu: `sudo apt install build-essential pkg-config libssl-dev libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev`
- Windows: Visual Studio C++ Build Tools and Microsoft Edge WebView2

```bash
pnpm install
BONDSMITH_REPO=jameshyojaelee/BondSmith native/rdkit-bridge/scripts/fetch-prebuilt.sh
cargo test --workspace --locked -- --test-threads=1
(cd apps/desktop && pnpm dlx @tauri-apps/cli@2 dev)
```

## Citation

If you use BondSmith in your research, please cite it:

> Lee, J. H., & BondSmith Contributors. *BondSmith* [Computer software]. Zenodo. https://doi.org/10.5281/zenodo.25662206

This DOI covers all versions. To cite the exact version you used, take its DOI from the [Zenodo page](https://doi.org/10.5281/zenodo.25662206).

## Acknowledgments

Special thanks to [@Paivel](https://github.com/Paivel) (Pavel Sakharov) for thorough real-world 1D/2D Bruker NMR testing and detailed feedback in [Issue #12](https://github.com/jameshyojaelee/BondSmith/issues/12) and [Issue #13](https://github.com/jameshyojaelee/BondSmith/issues/13).

## License

[MIT](LICENSE). See [CONTRIBUTING.md](.github/CONTRIBUTING.md) before sending a patch.

<sub>TopSpin® is a trademark of Bruker BioSpin. BondSmith is an independent project and is not affiliated with, endorsed by, or sponsored by any commercial chemistry drawing, analytical instrument, or spectroscopy software vendor.</sub>
