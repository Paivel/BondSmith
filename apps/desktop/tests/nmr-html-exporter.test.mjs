import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const desktopDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

describe("nmrHtmlExporter & external URL safety", () => {
  let server;
  let exporter;
  let markdownChem;

  before(async () => {
    server = await createServer({
      root: desktopDir,
      configFile: false,
      cacheDir: path.join(desktopDir, "node_modules/.vite-nmr-html-test"),
      server: { middlewareMode: true, hmr: false, ws: false, watch: null },
      optimizeDeps: { noDiscovery: true, include: [] },
      appType: "custom",
      logLevel: "error",
    });
    exporter = await server.ssrLoadModule("/src/wasm/nmrHtmlExporter.ts");
    markdownChem = await server.ssrLoadModule("/src/components/MarkdownChem.tsx");
  });

  after(() => server?.close());

  test("generateAirgappedNmrHtml uses 1.3.x default version and embeds air-gapped CSP", () => {
    const html = exporter.generateAirgappedNmrHtml({
      title: "Study 1",
      compounds: [
        {
          id: "c1",
          code: "1a",
          name: "Ibuprofen",
          formula: "C13H18O2",
          smiles: "CC(C)Cc1ccc(C(C)C(=O)O)cc1",
          experimentalText: "1H NMR (500 MHz, CDCl3)",
          spectra1D: [],
        },
      ],
    });
    assert.match(html, /default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'none';/);
    assert.match(html, /BondSmith v1\.3\.\d+/);
  });

  test("generateAirgappedNmrHtml prevents stored XSS via DOM textContent and inert data-URI SVG img", () => {
    const xssPayload = `"><img src=x onerror=alert(1)></script><script>alert(2)</script>`;
    const evilSvg = `<svg viewBox="0 0 100 100"><script>alert(3)</script><foreignObject><body onload="alert(4)"/></foreignObject><circle cx="10" cy="10" r="5" onfocus="alert(5)"/></svg>`;

    const html = exporter.generateAirgappedNmrHtml({
      title: `Title ${xssPayload}`,
      bondsmithVersion: "1.3.3",
      compounds: [
        {
          id: "c_xss",
          code: `1a${xssPayload}`,
          name: `Name${xssPayload}`,
          formula: `C6H6${xssPayload}`,
          smiles: `c1ccccc1${xssPayload}`,
          structureSvg: evilSvg,
          experimentalText: `Exp${xssPayload}`,
          spectra1D: [
            {
              id: `s1${xssPayload}`,
              name: "1H",
              nucleus: "1H",
              spectrometerMhz: 500,
              solvent: "CDCl3",
              pulprog: "zg30",
              rawSha256: "abc123",
              ppmLeft: 10,
              ppmRight: 0,
              multiplets: [
                {
                  id: `m1${xssPayload}`,
                  label: `H1${xssPayload}`,
                  ppmCenter: 7.26,
                  ppmHigh: 7.3,
                  ppmLow: 7.2,
                  normalizedH: 1,
                  multiplicity: `s${xssPayload}`,
                  jHz: [7.5],
                },
              ],
            },
          ],
          spectra2D: [
            {
              id: "s2",
              name: "HSQC",
              experiment: "HSQC",
              f2Nucleus: "1H",
              f1Nucleus: "13C",
              f2Mhz: 500,
              f1Mhz: 125,
              solvent: "CDCl3",
              f2MinPpm: 0,
              f2MaxPpm: 10,
              f1MinPpm: 0,
              f1MaxPpm: 160,
              levels: [],
              crossPeaks: [
                {
                  id: `p1${xssPayload}`,
                  f2Ppm: 7.26,
                  f1Ppm: 77.16,
                  label: `C1${xssPayload}`,
                  isPositive: true,
                },
              ],
            },
          ],
        },
      ],
    });

    // Explicit version is emitted
    assert.match(html, /BondSmith v1\.3\.\d+/);

    // No innerHTML assignments anywhere in the emitted viewer script
    assert.equal(html.includes(".innerHTML"), false, "emitted viewer script must not use innerHTML");

    // Title tag and heading must be HTML-escaped (no raw unescaped script tag breakout)
    assert.equal(html.includes("<script>alert("), false);
    assert.equal(html.includes("<img src=x onerror="), false);

    // Extract inline JSON payload and verify structureSvg is encoded as a base64 data URI, not raw SVG
    const match = /<script id="bondsmith-bundle" type="application\/json">([\s\S]*?)<\/script>/.exec(html);
    assert.ok(match, "expected inline bundle script tag");
    const parsed = JSON.parse(match[1]);
    assert.equal(parsed.compounds.length, 1);
    const svgUri = parsed.compounds[0].structureSvg;
    assert.equal(typeof svgUri, "string");
    assert.ok(
      svgUri.startsWith("data:image/svg+xml;base64,"),
      "structureSvg must be encoded as data:image/svg+xml;base64, URI for inert <img> rendering",
    );
    const decodedSvg = Buffer.from(svgUri.slice("data:image/svg+xml;base64,".length), "base64").toString("utf8");
    assert.match(decodedSvg, /xmlns="http:\/\/www\.w3\.org\/2000\/svg"/);

    // Viewer script creates an <img> element gated on data:image/svg+xml;base64,
    assert.ok(html.includes('document.createElement("img")'));
    assert.ok(html.includes('indexOf("data:image/svg+xml;base64,")===0'));

    // Non-SVG structure strings must be rejected to null
    const nonSvgHtml = exporter.generateAirgappedNmrHtml({
      title: "Non-SVG",
      compounds: [
        {
          id: "c2",
          code: "2",
          name: "Plain",
          formula: "CH4",
          smiles: "C",
          structureSvg: "<img src=x onerror=alert(1)>",
          experimentalText: "",
          spectra1D: [],
        },
      ],
    });
    const nonSvgMatch = /<script id="bondsmith-bundle" type="application\/json">([\s\S]*?)<\/script>/.exec(nonSvgHtml);
    assert.equal(JSON.parse(nonSvgMatch[1]).compounds[0].structureSvg, null);
  });

  test("isSafeExternalUrl allows only http/https URLs and rejects script/data/file schemes", () => {
    assert.equal(markdownChem.isSafeExternalUrl("https://doi.org/10.1021/ja0000001"), true);
    assert.equal(markdownChem.isSafeExternalUrl("http://127.0.0.1:8080/test"), true);
    assert.equal(markdownChem.isSafeExternalUrl("javascript:alert(1)"), false);
    assert.equal(markdownChem.isSafeExternalUrl("JAVASCRIPT:alert(1)"), false);
    assert.equal(markdownChem.isSafeExternalUrl("data:text/html,<script>alert(1)</script>"), false);
    assert.equal(markdownChem.isSafeExternalUrl("file:///etc/passwd"), false);
    assert.equal(markdownChem.isSafeExternalUrl("vbscript:msgbox(1)"), false);
    assert.equal(markdownChem.isSafeExternalUrl(""), false);
  });
});
