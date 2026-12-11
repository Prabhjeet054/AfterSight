import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { App } from "./App";
import "./styles.css";

// No context menu in release builds, so there is no "Inspect Element"; the
// devtools themselves are compiled out of release builds on the Rust side.
if (import.meta.env.PROD) {
  document.addEventListener("contextmenu", (event) => {
    event.preventDefault();
  });
}

async function boot(): Promise<void> {
  // Browser-mock mode: fixture data instead of the Tauri commands. Vite
  // replaces the condition at build time, so a normal build drops this branch
  // and the mock module with it (scripts/check-release.sh checks dist/).
  if (import.meta.env.VITE_MOCK === "1") {
    const { installMock } = await import("./mock/backend");
    await installMock();
  }
  const root = document.getElementById("root");
  if (root === null) {
    throw new Error("missing #root");
  }
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
}

void boot();
