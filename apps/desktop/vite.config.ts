import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Tauri serves the build from `dist`; `tauri dev` loads the dev server on a
// fixed port that `devCsp` in src-tauri/tauri.conf.json allows.
export default defineConfig({
  plugins: [react(), tailwindcss()],
  clearScreen: false,
  server: { port: 1420, strictPort: true, host: "localhost" },
  envPrefix: ["VITE_"],
  build: {
    target: "safari16",
    sourcemap: false,
    // Keep every asset a file: an inlined data: URL would need a wider CSP.
    assetsInlineLimit: 0,
    outDir: "dist",
    emptyOutDir: true,
  },
});
