// Privacy: what is never captured, how text is scrubbed, how long history is
// kept, what MCP clients may see, who holds an API token, and how to delete
// history, including everything at once.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import { useEffect, useId, useMemo, useState, type SubmitEvent } from "react";

import { formatTime } from "../lib/format";
import {
  CommandError,
  DELETE_ALL_PHRASE,
  ipc,
  type CatalogApp,
  type PrivacySettings,
  type PrivacyUpdate,
  type Storage,
  type TokenSummary,
} from "../lib/ipc";
import { formatBytes } from "../lib/status";
import { describe, useApp } from "../store";
import { Button, Meter, Notice, Section, inputClass } from "./ui";

const BUNDLE_ID = /^[A-Za-z0-9._-]{1,255}$/;

type Saver = (update: PrivacyUpdate) => Promise<boolean>;

export function PrivacyScreen() {
  const [settings, setSettings] = useState<PrivacySettings | null>(null);
  const [catalog, setCatalog] = useState<readonly CatalogApp[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<string | null>(null);
  const [weaker, setWeaker] = useState<{ update: PrivacyUpdate; message: string } | null>(null);

  useEffect(() => {
    ipc
      .privacy()
      .then(setSettings)
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
    ipc
      .appCatalog()
      .then(setCatalog)
      .catch(() => {
        // Without the catalog, apps are added by bundle id.
      });
  }, []);

  const apply = async (update: PrivacyUpdate, confirmWeaken: boolean): Promise<boolean> => {
    setError(null);
    setSaved(null);
    try {
      setSettings(await ipc.updatePrivacy(update, confirmWeaken));
      setSaved("Saved.");
      return true;
    } catch (failure: unknown) {
      if (failure instanceof CommandError && failure.code === "needs_confirmation") {
        setWeaker({ update, message: failure.message });
      } else {
        setError(describe(failure));
      }
      return false;
    }
  };
  const save: Saver = (update) => apply(update, false);

  return (
    <div className="mx-auto flex max-w-3xl flex-col gap-7 px-8 pb-10 pt-7">
      <h1 className="text-[26px] leading-tight text-fg">Privacy</h1>
      <div aria-live="polite" className="flex flex-col gap-2">
        {error !== null && <Notice tone="error">{error}</Notice>}
        {saved !== null && <Notice tone="ok">{saved}</Notice>}
      </div>
      {settings === null ? (
        error === null && <p className="text-sm text-muted">Loading…</p>
      ) : (
        <>
          <Section
            id="excluded-apps"
            title="Apps never captured"
            description="Nothing is recorded while one of these apps is in front: no image, no text."
          >
            <AppListEditor
              label="Excluded apps"
              ids={settings.excluded_bundle_ids}
              defaults={settings.default_excluded_bundle_ids}
              catalog={catalog}
              onChange={(ids) => save({ excluded_bundle_ids: ids })}
            />
          </Section>
          <Section
            id="title-patterns"
            title="Window titles never captured"
            description="A window whose title matches one of these patterns is skipped. * matches any text; matching ignores case."
          >
            <PatternEditor
              patterns={settings.excluded_window_title_patterns}
              onChange={(patterns) => save({ excluded_window_title_patterns: patterns })}
            />
            <label className="flex items-center gap-2 text-sm text-fg-soft">
              <input
                type="checkbox"
                checked={settings.skip_private_browsing}
                onChange={(event) => void save({ skip_private_browsing: event.target.checked })}
                className="size-4 accent-[var(--as-accent)]"
              />
              Skip private and incognito browser windows
            </label>
          </Section>
          <Section
            id="scrub-level"
            title="Text scrubbing"
            description="Captured text is scrubbed on this Mac before it is saved. Removed items show as “redacted” chips."
          >
            <fieldset className="flex flex-col gap-2">
              <legend className="sr-only">Scrub level</legend>
              {(
                [
                  ["strict", "Strict (recommended)", "Also removes shorter random-looking strings and card-shaped numbers that fail the card checksum. Some harmless text is removed too."],
                  ["standard", "Standard", "Removes only random-looking strings that are clearly secrets, and only card numbers that pass the checksum. Passwords, keys, tokens, emails, phone numbers, and seed phrases are removed at both levels."],
                ] as const
              ).map(([value, label, detail]) => (
                <label key={value} className="flex gap-3 rounded-md border border-line p-3 text-sm has-[:checked]:border-accent">
                  <input
                    type="radio"
                    name="scrub-level"
                    value={value}
                    checked={settings.scrub_level === value}
                    onChange={() => void save({ scrub_level: value })}
                    className="mt-0.5 accent-[var(--as-accent)]"
                  />
                  <span>
                    <span className="font-medium text-fg">{label}</span>
                    <span className="mt-0.5 block text-muted">{detail}</span>
                  </span>
                </label>
              ))}
            </fieldset>
          </Section>
          <RetentionSection settings={settings} save={save} />
          <Section
            id="mcp-apps"
            title="Hidden from AI assistants (MCP)"
            description="Frames from these apps are never returned to MCP clients such as Claude Desktop, even though they stay in your own history."
          >
            <AppListEditor
              label="Apps hidden from MCP"
              ids={settings.mcp_excluded_bundle_ids}
              defaults={settings.default_mcp_excluded_bundle_ids}
              catalog={catalog}
              onChange={(ids) => save({ mcp_excluded_bundle_ids: ids })}
            />
          </Section>
        </>
      )}
      <TokensSection />
      <ForgetSection />
      <ExportSection />
      <DeleteAllSection />
      <WeakenDialog
        pending={weaker}
        onCancel={() => {
          setWeaker(null);
        }}
        onConfirm={() => {
          const pending = weaker;
          setWeaker(null);
          if (pending !== null) {
            void apply(pending.update, true);
          }
        }}
      />
    </div>
  );
}

function WeakenDialog({
  pending,
  onCancel,
  onConfirm,
}: {
  readonly pending: { readonly message: string } | null;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}) {
  return (
    <AlertDialog.Root
      open={pending !== null}
      onOpenChange={(open) => {
        if (!open) {
          onCancel();
        }
      }}
    >
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[28rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
          <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">Record more than before?</AlertDialog.Title>
          <AlertDialog.Description className="text-sm text-fg-soft">
            {pending?.message} This change lets Aftersight capture or keep content it skipped until now.
          </AlertDialog.Description>
          <div className="flex justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button>Keep current setting</Button>
            </AlertDialog.Cancel>
            <AlertDialog.Action asChild>
              <Button variant="danger" onClick={onConfirm}>
                Make the change
              </Button>
            </AlertDialog.Action>
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}

/** A list of bundle ids with names, and a filter box to add running or installed apps. */
export function AppListEditor({
  label,
  ids,
  defaults,
  catalog,
  onChange,
}: {
  readonly label: string;
  readonly ids: readonly string[];
  readonly defaults: readonly string[];
  readonly catalog: readonly CatalogApp[];
  readonly onChange: (ids: readonly string[]) => Promise<boolean>;
}) {
  const [filter, setFilter] = useState("");
  const filterId = useId();
  const names = useMemo(() => new Map(catalog.map((app) => [app.bundle_id, app.name])), [catalog]);
  const listed = useMemo(() => new Set(ids), [ids]);
  const typed = filter.trim();
  const matches = useMemo(() => {
    const needle = typed.toLowerCase();
    if (needle === "") {
      return catalog.filter((app) => app.running && !listed.has(app.bundle_id)).slice(0, 8);
    }
    return catalog
      .filter(
        (app) =>
          !listed.has(app.bundle_id) &&
          (app.name.toLowerCase().includes(needle) || app.bundle_id.toLowerCase().includes(needle)),
      )
      .slice(0, 8);
  }, [catalog, listed, typed]);
  const rawId = BUNDLE_ID.test(typed) && typed.includes(".") && !listed.has(typed) && !names.has(typed);

  const add = async (id: string) => {
    if (await onChange([...ids, id])) {
      setFilter("");
    }
  };

  return (
    <div className="flex flex-col gap-3">
      <ul aria-label={label} className="flex flex-col divide-y divide-line rounded-md border border-line">
        {ids.length === 0 && <li className="px-3 py-2 text-sm text-muted">None.</li>}
        {ids.map((id) => (
          <li key={id} className="flex items-center gap-3 px-3 py-2 text-sm">
            <span className="min-w-0 flex-1">
              <span className="text-fg">{names.get(id) ?? id}</span>
              {names.has(id) && <span className="ml-2 text-xs text-faint">{id}</span>}
              {defaults.includes(id) && (
                <span className="ml-2 rounded bg-raised px-1.5 py-0.5 text-[11px] text-muted">default</span>
              )}
            </span>
            <Button
              variant="ghost"
              aria-label={`Remove ${names.get(id) ?? id}`}
              onClick={() => void onChange(ids.filter((entry) => entry !== id))}
            >
              Remove
            </Button>
          </li>
        ))}
      </ul>
      <div className="flex flex-col gap-2">
        <label className="text-xs text-muted" htmlFor={filterId}>
          Add an app: type a name or a bundle id
        </label>
        <input
          id={filterId}
          value={filter}
          onChange={(event) => {
            setFilter(event.target.value);
          }}
          placeholder={typed === "" ? "Running apps are listed below" : undefined}
          autoComplete="off"
          spellCheck={false}
          className={inputClass}
        />
        <ul aria-label={`Apps to add to ${label}`} className="flex flex-wrap gap-2">
          {matches.map((app) => (
            <li key={app.bundle_id}>
              <Button variant="ghost" className="border border-line" onClick={() => void add(app.bundle_id)}>
                + {app.name}
                {app.running && <span className="ml-1 text-xs text-faint">running</span>}
              </Button>
            </li>
          ))}
          {rawId && (
            <li>
              <Button variant="ghost" className="border border-line" onClick={() => void add(typed)}>
                + {typed}
              </Button>
            </li>
          )}
        </ul>
      </div>
    </div>
  );
}

function PatternEditor({
  patterns,
  onChange,
}: {
  readonly patterns: readonly string[];
  readonly onChange: (patterns: readonly string[]) => Promise<boolean>;
}) {
  const [draft, setDraft] = useState("");
  const typed = draft.trim();
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (typed !== "" && !patterns.includes(typed) && (await onChange([...patterns, typed]))) {
      setDraft("");
    }
  };
  return (
    <div className="flex flex-col gap-2">
      <ul aria-label="Window title patterns" className="flex flex-col divide-y divide-line rounded-md border border-line">
        {patterns.length === 0 && <li className="px-3 py-2 text-sm text-muted">None.</li>}
        {patterns.map((pattern) => (
          <li key={pattern} className="flex items-center gap-3 px-3 py-2 text-sm">
            <code className="min-w-0 flex-1 truncate text-fg">{pattern}</code>
            <Button
              variant="ghost"
              aria-label={`Remove pattern ${pattern}`}
              onClick={() => void onChange(patterns.filter((entry) => entry !== pattern))}
            >
              Remove
            </Button>
          </li>
        ))}
      </ul>
      <form onSubmit={(event) => void submit(event)} className="flex gap-2">
        <label htmlFor="pattern-draft" className="sr-only">
          New window title pattern
        </label>
        <input
          id="pattern-draft"
          value={draft}
          maxLength={256}
          onChange={(event) => {
            setDraft(event.target.value);
          }}
          placeholder="*Private*, Bank — *"
          className={`${inputClass} flex-1`}
        />
        <Button type="submit" disabled={typed === "" || patterns.includes(typed)}>
          Add pattern
        </Button>
      </form>
    </div>
  );
}

function RetentionSection({ settings, save }: { readonly settings: PrivacySettings; readonly save: Saver }) {
  const [days, setDays] = useState(String(settings.keep_days));
  const [cap, setCap] = useState(String(settings.max_storage_gb));
  const [storage, setStorage] = useState<Storage | null>(null);
  const [storageError, setStorageError] = useState<string | null>(null);
  const dataVersion = useApp((state) => state.dataVersion);

  useEffect(() => {
    ipc
      .storage()
      .then(setStorage)
      .catch((failure: unknown) => {
        setStorageError(describe(failure));
      });
  }, [dataVersion, settings.max_storage_gb]);

  const daysValue = Number(days);
  const capValue = Number(cap);
  const daysValid = Number.isInteger(daysValue) && daysValue >= 1 && daysValue <= 3650;
  const capValid = Number.isInteger(capValue) && capValue >= 1 && capValue <= 100_000;
  const changed = daysValue !== settings.keep_days || capValue !== settings.max_storage_gb;

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    // Enter in a field submits too; the disabled button alone is not the check.
    if (!daysValid || !capValid || !changed) {
      return;
    }
    const update: { keep_days?: number; max_storage_gb?: number } = {};
    if (daysValue !== settings.keep_days) {
      update.keep_days = daysValue;
    }
    if (capValue !== settings.max_storage_gb) {
      update.max_storage_gb = capValue;
    }
    void save(update);
  };

  return (
    <Section
      id="retention"
      title="History and storage"
      description="Frames older than this are deleted, and the oldest frames go first when the cap is reached."
    >
      <form onSubmit={submit} className="flex flex-wrap items-end gap-4">
        <div className="flex flex-col gap-1">
          <label htmlFor="keep-days" className="text-xs text-muted">
            Keep history for (days)
          </label>
          <input
            id="keep-days"
            type="number"
            inputMode="numeric"
            min={1}
            max={3650}
            value={days}
            aria-invalid={!daysValid}
            onChange={(event) => {
              setDays(event.target.value);
            }}
            className={`${inputClass} w-32`}
          />
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="storage-cap" className="text-xs text-muted">
            Storage cap (GB)
          </label>
          <input
            id="storage-cap"
            type="number"
            inputMode="numeric"
            min={1}
            max={100000}
            value={cap}
            aria-invalid={!capValid}
            onChange={(event) => {
              setCap(event.target.value);
            }}
            className={`${inputClass} w-32`}
          />
        </div>
        <Button type="submit" variant="primary" disabled={!daysValid || !capValid || !changed}>
          Save
        </Button>
      </form>
      {(!daysValid || !capValid) && (
        <p className="text-xs text-danger-fg">Days are 1 to 3650; the cap is 1 to 100000 GB.</p>
      )}
      {storageError !== null && <Notice tone="error">{storageError}</Notice>}
      {storage !== null && <StorageUsage storage={storage} />}
    </Section>
  );
}

export function StorageUsage({ storage }: { readonly storage: Storage }) {
  const text = `${formatBytes(storage.used_bytes)} of ${formatBytes(storage.cap_bytes)}`;
  return (
    <div className="flex flex-col gap-2">
      <div className="flex justify-between text-sm">
        <span className="text-fg">
          {storage.partial ? "At least " : ""}
          {text} used
        </span>
        <span className="text-muted">
          {storage.disk_free_bytes === null ? "" : `${formatBytes(storage.disk_free_bytes)} free on disk`}
        </span>
      </div>
      <Meter label="Storage used" value={storage.used_bytes} max={storage.cap_bytes} text={text} />
      <p className="text-xs text-muted">
        Screenshots {formatBytes(storage.media_bytes)} · database and other files{" "}
        {formatBytes(Math.max(0, storage.used_bytes - storage.media_bytes))}
      </p>
    </div>
  );
}

const PROTECTED = (name: string) => name === "desktop" || name.startsWith("cli-session");

function TokensSection() {
  const [tokens, setTokens] = useState<readonly TokenSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [revoking, setRevoking] = useState<TokenSummary | null>(null);
  const [version, setVersion] = useState(0);

  useEffect(() => {
    ipc
      .tokens()
      .then((list) => {
        setTokens(list.tokens);
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  }, [version]);

  const revoke = async () => {
    if (revoking === null) {
      return;
    }
    try {
      await ipc.revokeToken(revoking.id);
      setError(null);
    } catch (failure: unknown) {
      setError(describe(failure));
    } finally {
      setRevoking(null);
      setVersion((count) => count + 1);
    }
  };

  return (
    <Section
      id="tokens"
      title="API tokens"
      description="Programs that read your history through the local API. Secrets are never shown again after creation; revoke a token you no longer use."
    >
      {error !== null && <Notice tone="error">{error}</Notice>}
      {tokens !== null && (
        <table className="w-full text-left text-sm">
          <caption className="sr-only">API tokens</caption>
          <thead className="text-xs text-muted">
            <tr>
              <th scope="col" className="py-1 font-normal">Name</th>
              <th scope="col" className="py-1 font-normal">Scope</th>
              <th scope="col" className="py-1 font-normal">Created</th>
              <th scope="col" className="py-1 font-normal">Last used</th>
              <th scope="col" className="py-1 font-normal">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody className="divide-y divide-line">
            {tokens.map((token) => (
              <tr key={token.id}>
                <td className="py-2 text-fg">{token.name}</td>
                <td className="py-2 text-fg-soft">{token.scope}</td>
                <td className="py-2 text-muted">{formatTime(token.created_at)}</td>
                <td className="py-2 text-muted">
                  {token.last_used_at === null ? "Never" : formatTime(token.last_used_at)}
                </td>
                <td className="py-2 text-right">
                  {PROTECTED(token.name) ? (
                    <span className="text-xs text-faint">
                      {token.name === "desktop" ? "This app" : "CLI session"}
                    </span>
                  ) : (
                    <Button
                      variant="ghost"
                      aria-label={`Revoke ${token.name}`}
                      onClick={() => {
                        setRevoking(token);
                      }}
                    >
                      Revoke
                    </Button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <AlertDialog.Root
        open={revoking !== null}
        onOpenChange={(open) => {
          if (!open) {
            setRevoking(null);
          }
        }}
      >
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
          <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[26rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
            <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">
              Revoke “{revoking?.name}”?
            </AlertDialog.Title>
            <AlertDialog.Description className="text-sm text-fg-soft">
              Anything using this token loses access immediately.
            </AlertDialog.Description>
            <div className="flex justify-end gap-2">
              <AlertDialog.Cancel asChild>
                <Button>Cancel</Button>
              </AlertDialog.Cancel>
              <Button variant="danger" onClick={() => void revoke()}>
                Revoke
              </Button>
            </div>
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </Section>
  );
}

function ForgetSection() {
  const askForget = useApp((state) => state.askForget);
  return (
    <Section
      id="forget"
      title="Forget recent history"
      description="Deletes every frame, screenshot, and piece of text from the last few minutes. To forget one minute, open a frame and choose “Forget this minute”."
    >
      <div className="flex gap-2">
        {[5, 15, 60].map((minutes) => (
          <Button
            key={minutes}
            onClick={() => {
              askForget(minutes);
            }}
          >
            Forget last {minutes} min…
          </Button>
        ))}
      </div>
    </Section>
  );
}

function ExportSection() {
  const [out, setOut] = useState("");
  const [includeAudio, setIncludeAudio] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const run = async () => {
    setBusy(true);
    setError(null);
    setMessage(null);
    const to = Date.now();
    const from = to - 24 * 60 * 60 * 1000;
    try {
      const result = await ipc.exportHistory(from, to, out, includeAudio);
      setMessage(
        `Exported ${result.frames} frame(s) and ${result.transcripts} transcript(s). Audit row ${result.audit_id}. The files are not encrypted.`,
      );
    } catch (failure: unknown) {
      setError(describe(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section
      id="export"
      title="Export history"
      description="Writes frames and scrubbed transcripts into a folder on this Mac. The copy is not encrypted. Vectors and speaker embeddings are never included."
    >
      <label className="flex flex-col gap-1 text-sm">
        Folder
        <input
          value={out}
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => {
            setOut(event.target.value);
          }}
          className={`${inputClass} w-full font-mono`}
          aria-label="Export folder"
        />
      </label>
      <label className="flex items-start gap-2 text-sm">
        <input
          type="checkbox"
          checked={includeAudio}
          onChange={(event) => {
            setIncludeAudio(event.target.checked);
          }}
        />
        <span>
          Also export decrypted audio (Ogg/Opus). Anyone who can read the folder can hear what was
          said, including words the transcript scrubbed.
        </span>
      </label>
      {message !== null && <Notice>{message}</Notice>}
      {error !== null && <Notice tone="error">{error}</Notice>}
      <div>
        <Button
          disabled={busy || out.trim() === ""}
          onClick={() => {
            void run();
          }}
        >
          {busy ? "Exporting…" : "Export the last 24 hours"}
        </Button>
      </div>
    </Section>
  );
}

/** Two confirmations: a warning, then the phrase typed out. */
export function DeleteAllSection() {
  const restartAfterErase = useApp((state) => state.restartAfterErase);
  const [step, setStep] = useState<"closed" | "warn" | "type">("closed");
  const [phrase, setPhrase] = useState("");
  const [removeModels, setRemoveModels] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const close = () => {
    setStep("closed");
    setPhrase("");
    setError(null);
  };

  const erase = async () => {
    setBusy(true);
    setError(null);
    try {
      await ipc.deleteAllData(phrase, removeModels);
      close();
      restartAfterErase();
    } catch (failure: unknown) {
      setError(describe(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section
      id="delete-all"
      title="Delete all data"
      description="Destroys the encryption key, then audio, transcripts, vectors, chat, speakers, consent records, screenshots, settings, tokens, and logs. Downloaded models stay unless you ask to remove them. Nothing captured can be recovered."
    >
      <div>
        <Button
          variant="danger"
          onClick={() => {
            setStep("warn");
          }}
        >
          Delete all data…
        </Button>
      </div>
      <AlertDialog.Root
        open={step !== "closed"}
        onOpenChange={(open) => {
          if (!open) {
            close();
          }
        }}
      >
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
          <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[30rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-danger/60 bg-surface p-6 shadow-overlay">
            {step === "warn" ? (
              <>
                <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">Delete all data?</AlertDialog.Title>
                <AlertDialog.Description asChild>
                  <div className="space-y-2 text-sm text-fg-soft">
                    <p>
                      Aftersight destroys its encryption key in the Keychain first. From that moment
                      everything it ever captured is unreadable, then the files are removed.
                    </p>
                    <ul className="list-disc space-y-1 pl-5">
                      <li>All history: screenshots, audio, transcripts, vectors, chat, and speaker names</li>
                      <li>Consent acknowledgements, settings, and exclusions</li>
                      <li>All API tokens; MCP clients and scripts lose access</li>
                      <li>The audit log and other logs</li>
                    </ul>
                    <p>Recording stops, and the app starts over at setup. Downloaded models stay on this Mac.</p>
                    <label className="flex items-start gap-2">
                      <input
                        type="checkbox"
                        checked={removeModels}
                        onChange={(event) => {
                          setRemoveModels(event.target.checked);
                        }}
                      />
                      <span>Also remove downloaded models</span>
                    </label>
                  </div>
                </AlertDialog.Description>
                <div className="flex justify-end gap-2">
                  <AlertDialog.Cancel asChild>
                    <Button>Cancel</Button>
                  </AlertDialog.Cancel>
                  <Button
                    variant="danger"
                    onClick={() => {
                      setStep("type");
                    }}
                  >
                    Continue…
                  </Button>
                </div>
              </>
            ) : (
              <form
                onSubmit={(event) => {
                  event.preventDefault();
                  if (phrase === DELETE_ALL_PHRASE) {
                    void erase();
                  }
                }}
                className="space-y-3"
              >
                <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">This cannot be undone</AlertDialog.Title>
                <AlertDialog.Description className="text-sm text-fg-soft">
                  To confirm, type <strong className="font-mono text-fg">{DELETE_ALL_PHRASE}</strong> below.
                </AlertDialog.Description>
                <label htmlFor="delete-phrase" className="sr-only">
                  Confirmation phrase
                </label>
                <input
                  id="delete-phrase"
                  value={phrase}
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(event) => {
                    setPhrase(event.target.value);
                  }}
                  className={`${inputClass} w-full font-mono`}
                />
                {error !== null && <Notice tone="error">{error}</Notice>}
                <div className="flex justify-end gap-2">
                  <AlertDialog.Cancel asChild>
                    <Button>Cancel</Button>
                  </AlertDialog.Cancel>
                  <Button type="submit" variant="danger" disabled={busy || phrase !== DELETE_ALL_PHRASE}>
                    {busy ? "Deleting…" : "Delete everything"}
                  </Button>
                </div>
              </form>
            )}
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </Section>
  );
}
