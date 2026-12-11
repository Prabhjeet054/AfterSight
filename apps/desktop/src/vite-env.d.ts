/// <reference types="vite/client" />

interface ImportMetaEnv {
  /** "1" runs the UI against fixture data (src/mock) instead of Tauri. */
  readonly VITE_MOCK?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
