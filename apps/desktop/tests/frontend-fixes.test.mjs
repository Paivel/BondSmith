import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const desktopDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

describe("Frontend stacked PR (#16/#17/#18) fixes", () => {
  let server;
  let helpers;
  let engineDownload;
  let studyStore;

  before(async () => {
    server = await createServer({
      root: desktopDir,
      configFile: false,
      cacheDir: path.join(desktopDir, "node_modules/.vite-frontend-fixes-test"),
      server: { middlewareMode: true, hmr: false, ws: false, watch: null },
      optimizeDeps: { noDiscovery: true, include: [] },
      appType: "custom",
      logLevel: "error",
    });
    helpers = await server.ssrLoadModule("/src/state/workspaceHelpers.ts");
    engineDownload = await server.ssrLoadModule("/src/ipc/engineDownload.ts");
    studyStore = await server.ssrLoadModule("/src/state/studyStore.ts");
  });

  after(() => server?.close());

  test("computePngExportDimensions keeps scale=4 for normal displays and caps large displays at <=16M px", () => {
    const normal = helpers.computePngExportDimensions(1200, 700, 4);
    assert.equal(normal.scale, 4);
    assert.equal(normal.bitmapWidth, 4800);
    assert.equal(normal.bitmapHeight, 2800);
    assert.ok(normal.bitmapWidth * normal.bitmapHeight <= helpers.MAX_PNG_EXPORT_PIXELS);

    const uhd = helpers.computePngExportDimensions(2560, 1440, 4);
    assert.ok(uhd.scale < 4);
    assert.ok(uhd.bitmapWidth * uhd.bitmapHeight <= helpers.MAX_PNG_EXPORT_PIXELS);

    const retina5k = helpers.computePngExportDimensions(5120, 2880, 4);
    assert.ok(retina5k.scale < 1.5);
    assert.ok(retina5k.bitmapWidth * retina5k.bitmapHeight <= helpers.MAX_PNG_EXPORT_PIXELS);
  });

  test("shouldDisarmInset disarms when switching to any other tool or mode", () => {
    const idle = {
      boxZoomActive: false,
      integrateActive: false,
      manualRefActive: false,
      activeHud: "none",
      manualPeakMode: false,
      pivotPickMode: false,
      assignMode: false,
    };
    assert.equal(helpers.shouldDisarmInset(idle), false);
    assert.equal(helpers.shouldDisarmInset({ ...idle, boxZoomActive: true }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, integrateActive: true }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, manualRefActive: true }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, activeHud: "phase" }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, activeHud: "baseline" }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, manualPeakMode: true }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, pivotPickMode: true }), true);
    assert.equal(helpers.shouldDisarmInset({ ...idle, assignMode: true }), true);
  });

  test("buildHeightLockRecipeKey reacts to phase, baseline, and solvent referencing changes", () => {
    const base = {
      recipeVersion: 1,
      topspinShown: false,
      fullPpmLeft: 12,
      fullPpmRight: -1,
      ph0Deg: 0,
      ph1Deg: 0,
      arplsEnabled: true,
      arplsLog10Lambda: 6,
      solventRefPpm: 7.26,
    };
    const k0 = helpers.buildHeightLockRecipeKey(base);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, ph0Deg: 12.5 }), k0);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, ph1Deg: -3.2 }), k0);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, arplsEnabled: false }), k0);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, arplsLog10Lambda: 7.5 }), k0);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, solventRefPpm: 7.27 }), k0);
    assert.notEqual(helpers.buildHeightLockRecipeKey({ ...base, solventRefPpm: null }), k0);
  });

  test("computeTopspinViewport shifts on matched sweep width, avoids shift on cropped 1r, and falls back when collapsed", () => {
    // 1. Same sweep width (15 ppm) with +0.25 ppm referencing shift
    const shifted = helpers.computeTopspinViewport(
      { ppmLeft: 8.0, ppmRight: 6.5, fullPpmLeft: 14.0, fullPpmRight: -1.0 },
      { ppm_left: 14.25, ppm_right: -0.75 },
    );
    assert.equal(shifted.ppmLeft, 8.25);
    assert.equal(shifted.ppmRight, 6.75);

    // 2. Cropped TopSpin 1r (sweep width changed >0.5%): do NOT shift by left-edge delta (-4.0 ppm)
    const cropped = helpers.computeTopspinViewport(
      { ppmLeft: 8.0, ppmRight: 6.5, fullPpmLeft: 14.0, fullPpmRight: -1.0 },
      { ppm_left: 10.0, ppm_right: 0.0 },
    );
    assert.equal(cropped.ppmLeft, 8.0);
    assert.equal(cropped.ppmRight, 6.5);

    // 3. Zoomed window lies completely outside cropped 1r -> nextLeft <= nextRight -> full spectrum fallback
    const collapsed = helpers.computeTopspinViewport(
      { ppmLeft: 13.0, ppmRight: 11.5, fullPpmLeft: 14.0, fullPpmRight: -1.0 },
      { ppm_left: 10.0, ppm_right: 0.0 },
    );
    assert.equal(collapsed.ppmLeft, 10.0);
    assert.equal(collapsed.ppmRight, 0.0);

    // 4. Already full spectrum -> adopts new full bounds directly
    const full = helpers.computeTopspinViewport(
      { ppmLeft: 14.0, ppmRight: -1.0, fullPpmLeft: 14.0, fullPpmRight: -1.0 },
      { ppm_left: 10.0, ppm_right: 0.0 },
    );
    assert.equal(full.ppmLeft, 10.0);
    assert.equal(full.ppmRight, 0.0);
  });

  test("planMultiFileLeaveStep protects dirty File B when discarding File A and avoids re-prompting discarded File A", () => {
    const filesBothDirty = [
      { id: 1, active: true, dirty: true },
      { id: 2, active: false, dirty: true },
    ];
    assert.equal(helpers.countOtherPendingDirtyFiles(filesBothDirty, []), 1);

    // User clicks Discard on File 1 -> MUST NOT proceed; must switch to File 2
    const step1 = helpers.planMultiFileLeaveStep(filesBothDirty, [], "discard");
    assert.equal(step1.proceed, false);
    assert.equal(step1.nextFileId, 2);
    assert.deepEqual(step1.discardedFileIds, [1]);

    // Now File 2 is active and File 1 is still dirty on disk (user chose to discard it)
    const filesAfterSwitch = [
      { id: 1, active: false, dirty: true },
      { id: 2, active: true, dirty: true },
    ];
    assert.equal(helpers.countOtherPendingDirtyFiles(filesAfterSwitch, step1.discardedFileIds), 0);

    // User clicks Save on File 2 -> File 2 becomes clean, File 1 is skipped -> proceed!
    const filesAfterSaveB = [
      { id: 1, active: false, dirty: true },
      { id: 2, active: true, dirty: false },
    ];
    const step2Save = helpers.planMultiFileLeaveStep(filesAfterSaveB, step1.discardedFileIds, "save");
    assert.equal(step2Save.proceed, true);

    // Alternatively, user clicks Discard on File 2 -> both discarded -> proceed!
    const step2Discard = helpers.planMultiFileLeaveStep(filesAfterSwitch, step1.discardedFileIds, "discard");
    assert.equal(step2Discard.proceed, true);
    assert.deepEqual(step2Discard.discardedFileIds, [1, 2]);
  });

  test("buildScopedOverlayTraceId prevents locked overlay ID collisions across open files", () => {
    const tr = { id: "cmpd_001::spec_1", compound_id: "cmpd_001", spectrum_id: "spec_1" };
    const idA = helpers.buildScopedOverlayTraceId(1, tr);
    const idB = helpers.buildScopedOverlayTraceId(2, tr);
    assert.equal(idA, "1::cmpd_001::spec_1");
    assert.equal(idB, "2::cmpd_001::spec_1");
    assert.notEqual(idA, idB);
  });

  test("pruneSelectedMultipletIds and countRemovedMultiplets handle stale/duplicate IDs cleanly", () => {
    const selected = ["M1", "M2", "M3"];
    const sameRef = helpers.pruneSelectedMultipletIds(selected, [{ id: "M1" }, { id: "M2" }, { id: "M3" }]);
    assert.equal(sameRef, selected);

    const pruned = helpers.pruneSelectedMultipletIds(selected, [{ id: "M1" }, { id: "M3" }]);
    assert.deepEqual(pruned, ["M1", "M3"]);

    const removed = helpers.countRemovedMultiplets(
      ["M1", "M1", "M_MISSING", "M2"],
      [{ id: "M1" }, { id: "M2" }, { id: "M3" }],
      [{ id: "M3" }],
    );
    assert.equal(removed, 2);
  });

  test("engineDownload validates \\0asm magic on !res.body fallback and prefers Content-Length", async () => {
    assert.equal(engineDownload.hasWasmMagic(new Uint8Array([0x00, 0x61, 0x73, 0x6d, 0x01])), true);
    assert.equal(engineDownload.hasWasmMagic(new Uint8Array([0x3c, 0x21, 0x44, 0x4f])), false);
    assert.equal(engineDownload.hasWasmMagic(new Uint8Array([0x00, 0x61, 0x73])), false);

    assert.equal(engineDownload.parseContentLength(new Headers({ "content-length": "20000000" })), 20_000_000);
    assert.equal(engineDownload.parseContentLength(new Headers()), null);
    assert.equal(engineDownload.computeDownloadFraction(10_000_000, 20_000_000), 0.5);
    assert.ok(
      Math.abs(
        engineDownload.computeDownloadFraction(6_800_000, null) -
          6_800_000 / engineDownload.FALLBACK_ENGINE_BYTES,
      ) < 1e-9,
    );

    const originalFetch = globalThis.fetch;
    try {
      // 1. !res.body fallback with invalid HTML payload MUST be rejected (retrying up to ATTEMPTS)
      let calls = 0;
      globalThis.fetch = async () => {
        calls += 1;
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-length": "15" }),
          body: null,
          arrayBuffer: async () => new TextEncoder().encode("<html>404</html>").buffer,
        };
      };
      await assert.rejects(
        () => engineDownload.downloadEngine("https://example.test/bad.wasm", async () => "ok"),
        /did not send the engine file/,
      );
      assert.equal(calls, 4);

      // 2. !res.body fallback with valid \0asm header succeeds on first attempt
      globalThis.fetch = async () => ({
        ok: true,
        status: 200,
        headers: new Headers({ "content-length": "8" }),
        body: null,
        arrayBuffer: async () => new Uint8Array([0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]).buffer,
      });
      const result = await engineDownload.downloadEngine("https://example.test/good.wasm", async (bytes) => bytes.length);
      assert.equal(result, 8);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  test("studyStore reset_for_new_study clears per-file HRMS, insets, integralBiases, and chromatogramOverlay", () => {
    const initial = studyStore.createInitialStudyWorkspaceState();
    const populated = studyStore.studyReducer(initial, {
      type: "patch",
      patch: {
        experimentalHrmsByCompound: {
          cmpd_001: {
            foundMz: 181.0495,
            calcdMz: 181.0495,
            adduct: "[M+H]+",
            deltaPpm: 0,
            source: "manual",
            verified: true,
          },
        },
        extraInsets: [
          { id: "in1", ppmHigh: 8, ppmLow: 7, xNorm: 0.1, yNorm: 0.1, wNorm: 0.3, hNorm: 0.3 },
        ],
        integralBiases: { M1: { bias: 0.1, slope: -0.02 } },
        chromatogramOverlay: {
          title: "UV",
          timesMin: [0, 1],
          intensities: [0, 100],
          yLabel: "mAU",
          peaks: [],
        },
      },
    });
    const slice = studyStore.extractPerFileTransient(populated);
    assert.equal(Object.keys(slice.experimentalHrmsByCompound).length, 1);
    assert.equal(slice.extraInsets.length, 1);
    assert.equal(Object.keys(slice.integralBiases).length, 1);
    assert.notEqual(slice.chromatogramOverlay, null);

    const cleared = studyStore.studyReducer(populated, { type: "reset_for_new_study" });
    assert.deepEqual(cleared.experimentalHrmsByCompound, {});
    assert.deepEqual(cleared.extraInsets, []);
    assert.deepEqual(cleared.integralBiases, {});
    assert.equal(cleared.chromatogramOverlay, null);
  });
});
