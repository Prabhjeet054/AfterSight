// Settings > Models: the signed manifest, and the Ollama models already on this Mac.
// Install progress stays in the window. The Ollama site opens through the vetted link.

import { useCallback, useEffect, useState } from "react";

import attributions from "../lib/model-attributions.json";
import { ipc, onEvent, type LlmModel, type ModelCard, type ModelInstallEvent } from "../lib/ipc";
import { describe } from "../store";
import { Button, Notice } from "./ui";

const LOAD_RETRIES = 3;
const LOAD_RETRY_MS = 1500;

async function withRetry<T>(call: () => Promise<T>): Promise<T> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await call();
    } catch (failure: unknown) {
      if (attempt >= LOAD_RETRIES) {
        throw failure;
      }
      await new Promise((resolve) => setTimeout(resolve, LOAD_RETRY_MS));
    }
  }
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const digits = value >= 10 ? 0 : 1;
  return `${value.toFixed(digits)} ${units[unit] ?? "B"}`;
}

export function ModelSettings() {
  const [models, setModels] = useState<readonly ModelCard[] | null>(null);
  const [llm, setLlm] = useState<readonly LlmModel[] | null>(null);
  const [chosen, setChosen] = useState<string | null>(null);
  const [progress, setProgress] = useState<ModelInstallEvent | null>(null);
  const [installing, setInstalling] = useState<string | null>(null);
  const [check, setCheck] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [llmError, setLlmError] = useState<string | null>(null);

  // The signed models and Ollama load separately: Ollama being off or
  // unreachable must not hide the signed models. A daemon that is restarting
  // answers 503 for a moment, so each list is retried a few times.
  const load = useCallback(() => {
    withRetry(() => ipc.listModels())
      .then((catalog) => {
        setModels(catalog.models);
        setError(null);
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
    withRetry(() => ipc.listLlmModels())
      .then((detected) => {
        setLlm(detected.models);
        setLlmError(null);
      })
      .catch((failure: unknown) => {
        setLlmError(describe(failure));
      });
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  useEffect(() => {
    const stop = onEvent("model-install", (payload) => {
      setProgress(payload as ModelInstallEvent);
    });
    return () => {
      void stop.then((unsubscribe) => {
        unsubscribe();
      });
    };
  }, []);

  const install = (id: string) => {
    setInstalling(id);
    setProgress(null);
    setError(null);
    ipc
      .installModel(id)
      .then(() => {
        setInstalling(null);
        load();
      })
      .catch((failure: unknown) => {
        setInstalling(null);
        setError(describe(failure));
      });
  };

  return (
    <div className="flex flex-col gap-4">
      {error !== null && <Notice tone="error">{error}</Notice>}
      <ul aria-label="Manifest models" className="flex flex-col gap-3">
        {(models ?? []).map((model) => (
          <li key={model.id} className="rounded-md border border-line p-3">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <p className="font-medium text-fg">{model.id}</p>
              <p className="text-xs text-muted">
                {model.installed ? "Installed and verified" : "Not installed"}
              </p>
            </div>
            <p className="mt-1 text-sm text-fg-soft">
              {`${model.kind} · ${formatBytes(model.size_bytes)} · Licence ${model.licence}${model.licence_allowed ? "" : " (not allowed)"} · ${model.min_ram_mb.toLocaleString()} MB RAM`}
            </p>
            <div className="mt-2">
              {model.installed ? (
                <Button
                  onClick={() => {
                    ipc
                      .removeModel(model.id)
                      .then(() => {
                        load();
                      })
                      .catch((failure: unknown) => {
                        setError(describe(failure));
                      });
                  }}
                >
                  Remove
                </Button>
              ) : (
                <Button
                  variant="secondary"
                  disabled={installing !== null || !model.licence_allowed}
                  onClick={() => {
                    install(model.id);
                  }}
                >
                  {installing === model.id ? "Installing…" : "Install"}
                </Button>
              )}
            </div>
            {installing === model.id && progress !== null && (
              <InstallBar event={progress} />
            )}
          </li>
        ))}
      </ul>
      <section aria-labelledby="ollama" className="flex flex-col gap-2">
        <h3 id="ollama" className="text-[17px] font-bold text-fg">
          Ollama
        </h3>
        <p className="text-sm text-muted">Models already installed by Ollama. Aftersight does not download them.</p>
        <ul aria-label="Ollama models" className="flex flex-col gap-2">
          {(llm ?? []).map((model) => (
            <li key={model.digest} className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-line px-3 py-2">
              <div>
                <p className="text-sm text-fg">{model.name}</p>
                <p className="text-xs text-muted">
                  {`${formatBytes(model.size)}${model.parameter_size === undefined ? "" : ` · ${model.parameter_size}`}${model.quantization === undefined ? "" : ` · ${model.quantization}`}`}
                </p>
                <p className="font-mono text-[11px] text-faint">{model.digest}</p>
              </div>
              <Button
                variant={chosen === model.digest ? "primary" : "secondary"}
                onClick={() => {
                  ipc
                    .selectLlmModel(model.name, model.digest)
                    .then((choice) => {
                      setChosen(choice.digest);
                      setError(null);
                    })
                    .catch((failure: unknown) => {
                      setError(describe(failure));
                    });
                }}
              >
                {chosen === model.digest ? "Selected" : "Select"}
              </Button>
            </li>
          ))}
        </ul>
        {llmError !== null && <Notice tone="error">{llmError}</Notice>}
        {llm !== null && llm.length === 0 && <p className="text-sm text-muted">Ollama reported no models.</p>}
        <div className="flex flex-wrap gap-2">
          <Button
            onClick={() => {
              ipc
                .checkLlm()
                .then((result) => {
                  setCheck(result.detail);
                })
                .catch((failure: unknown) => {
                  setError(describe(failure));
                });
            }}
          >
            Check connection
          </Button>
          <Button
            variant="ghost"
            onClick={() => {
              void ipc.openLink("ollama");
            }}
          >
            Open Ollama&apos;s site
          </Button>
        </div>
        {check !== null && <p role="status" className="text-sm text-fg-soft">{check}</p>}
      </section>
      <section className="flex flex-col gap-2" aria-labelledby="attributions">
        <h3 id="attributions" className="text-[15px] font-bold text-fg">
          About these models
        </h3>
        <ul aria-label="Model attributions" className="flex flex-col gap-2">
          {attributions.map((model) => (
            <li key={model.id} className="text-sm text-fg-soft">
              <span className="font-medium text-fg">{model.id}</span>
              <span className="text-muted"> · {model.licence} · {model.version}</span>
              <p>{model.notes}</p>
            </li>
          ))}
        </ul>
      </section>
    </div>
  );
}

function InstallBar({ event }: { readonly event: ModelInstallEvent }) {
  const max = event.total_bytes > 0 ? event.total_bytes : 1;
  const now = Math.min(event.done_bytes, max);
  const text = `${event.phase}: ${formatBytes(event.done_bytes)} of ${formatBytes(event.total_bytes)}`;
  return (
    <div className="mt-2">
      <div
        role="progressbar"
        aria-label="Model install"
        aria-valuemin={0}
        aria-valuemax={max}
        aria-valuenow={now}
        aria-valuetext={event.message ?? text}
        className="h-2 w-full overflow-hidden rounded-full bg-raised"
      >
        <div className="h-full rounded-full bg-accent" style={{ width: `${((now / max) * 100).toFixed(1)}%` }} />
      </div>
      <p className="mt-1 text-xs text-muted">{event.message ?? text}</p>
    </div>
  );
}
