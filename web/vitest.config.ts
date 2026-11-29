// Vitest configuration for the web package. Sits beside `vite.config.ts` so the
// `vite build` target keeps its dev-server / Tailwind setup, while vitest gets
// its own resolver. We do NOT enable the jsdom environment globally — most of
// the suite is pure logic (adapt, transcriptRows, transcriptEpoch,
// useTranscriptScroll, ConversationsPicker) and runs ~3× faster under
// `node`. Only the component-level DOM tests opt in via the per-file glob
// below.
//
// `environmentMatchGlobs` is the matching knob for that opt-in: any test file
// under `src/components/` runs under jsdom so future component tests inherit
// the environment automatically. Pure-logic files keep `node`.

import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react()],
  test: {
    environmentMatchGlobs: [
      ["src/components/**", "jsdom"],
      // Settings shell tests: the .tsx files need a DOM (the pure-logic
      // .test.ts files in the same directory stay on `node`).
      ["src/settings/**/*.test.tsx", "jsdom"],
      // Cloud pane/modal/banner are DOM components (design §G); the pure-logic
      // `types.test.ts` / `store.test.ts` in the same directory stay on `node`.
      ["src/cloud/**/*.test.tsx", "jsdom"],
      // Boot cloud-only test: needs DOM for the Boot component.
      ["src/Boot.cloudOnly.test.tsx", "jsdom"],
      // useMobileChats landOnChats test: needs DOM for the React hook.
      ["src/useMobileChats.landOnChats.test.tsx", "jsdom"],
      // mobileStorage landOnChats test: needs window.sessionStorage.
      ["src/mobileStorage.landOnChats.test.ts", "jsdom"],
    ],
    setupFiles: ["./vitest.setup.ts"],
  },
});
