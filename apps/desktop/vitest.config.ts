import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";

// Unit and component tests (Testing Library on happy-dom). Browser tests of
// the mock-mode UI are Playwright's, in e2e/.
export default defineConfig({
  plugins: [react()],
  test: {
    environment: "happy-dom",
    environmentOptions: { happyDOM: { url: "http://localhost/" } },
    include: ["src/**/*.test.{ts,tsx}"],
    setupFiles: ["src/test-setup.ts"],
    restoreMocks: true,
    testTimeout: 15_000,
  },
});
