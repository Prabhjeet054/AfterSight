// Small shared pieces styled with Tailwind. Every screen builds from these, so
// buttons, notices, and fields look and behave the same everywhere.

import { forwardRef, type ButtonHTMLAttributes, type ReactNode } from "react";

type Variant = "primary" | "secondary" | "danger" | "ghost";

const VARIANTS: Readonly<Record<Variant, string>> = {
  primary:
    "bg-accent text-on-accent hover:bg-accent-hover active:translate-y-px disabled:opacity-45 disabled:hover:bg-accent",
  secondary:
    "border border-line-strong bg-surface text-fg hover:border-fg-soft hover:bg-raised active:bg-control disabled:border-line disabled:text-faint disabled:hover:bg-surface",
  danger:
    "bg-danger text-on-danger hover:bg-danger-hover active:translate-y-px disabled:opacity-45 disabled:hover:bg-danger",
  ghost: "text-fg-soft hover:bg-raised hover:text-fg active:bg-control disabled:text-faint disabled:hover:bg-transparent",
};

export const Button = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & { readonly variant?: Variant }
>(function Button({ variant = "secondary", className = "", type = "button", ...props }, ref) {
  return (
    <button
      ref={ref}
      type={type}
      className={`inline-flex h-8 items-center justify-center gap-1.5 whitespace-nowrap rounded-md px-3 text-[13px] font-semibold tracking-[0.005em] transition-[background-color,border-color,color,transform] duration-150 ease-out focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-not-allowed ${VARIANTS[variant]} ${className}`}
      {...props}
    />
  );
});

const NOTICE_TONES = {
  info: { box: "border-line-strong bg-raised text-fg", mark: "bg-muted" },
  warn: { box: "border-warn/45 bg-warn-tint text-warn-fg", mark: "bg-warn" },
  error: { box: "border-danger/50 bg-danger-tint text-danger-fg", mark: "bg-danger" },
  ok: { box: "border-ok/45 bg-ok-tint text-ok-fg", mark: "bg-ok" },
} as const;

export function Notice({
  tone = "info",
  children,
}: {
  readonly tone?: "info" | "warn" | "error" | "ok";
  readonly children: ReactNode;
}) {
  const style = NOTICE_TONES[tone];
  return (
    <div
      role={tone === "error" ? "alert" : "status"}
      className={`flex items-start gap-2.5 rounded-md border px-3 py-2.5 text-sm leading-snug ${style.box}`}
    >
      <span aria-hidden="true" className={`mt-[0.4em] inline-block size-1.5 shrink-0 rounded-full ${style.mark}`} />
      <div className="min-w-0 flex-1">{children}</div>
    </div>
  );
}

export function StatusDot({ state }: { readonly state: "recording" | "paused" | "degraded" | "faulted" }) {
  const colors = {
    recording: "bg-danger animate-[rec-pulse_2.4s_ease-in-out_infinite]",
    paused: "bg-muted",
    degraded: "bg-warn",
    faulted: "bg-danger ring-[3px] ring-danger/30",
  } as const;
  return <span aria-hidden="true" className={`inline-block size-2.5 shrink-0 rounded-full ${colors[state]}`} />;
}

/** A key cap, for shortcut hints. */
export function Kbd({ children }: { readonly children: ReactNode }) {
  return (
    <kbd className="inline-flex min-w-[1.4rem] items-center justify-center rounded-sm border border-line-strong border-b-2 bg-surface px-1 py-px font-mono text-[10.5px] leading-tight text-muted">
      {children}
    </kbd>
  );
}

/** A titled block on a settings-style screen. */
export function Section({
  id,
  title,
  description,
  children,
}: {
  readonly id: string;
  readonly title: string;
  readonly description?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <section aria-labelledby={id} className="flex flex-col gap-3 border-b border-line pb-7 pt-1 last:border-b-0">
      <div>
        <h2 id={id} className="text-[17px] font-bold text-fg">
          {title}
        </h2>
        {description !== undefined && <p className="mt-1 max-w-[68ch] text-sm text-muted">{description}</p>}
      </div>
      {children}
    </section>
  );
}

/** A horizontal usage bar with its numbers exposed to assistive tech. */
export function Meter({
  label,
  value,
  max,
  text,
}: {
  readonly label: string;
  readonly value: number;
  readonly max: number;
  readonly text: string;
}) {
  const ratio = max > 0 ? Math.min(1, value / max) : 0;
  const tone = ratio >= 0.9 ? "bg-danger" : ratio >= 0.75 ? "bg-warn" : "bg-accent";
  return (
    <div
      role="meter"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={max}
      aria-valuenow={Math.min(value, max)}
      aria-valuetext={text}
      className="h-1.5 w-full overflow-hidden rounded-xs bg-control"
    >
      <div
        className={`h-full transition-[width] duration-300 ease-out ${tone}`}
        style={{ width: `${(ratio * 100).toFixed(2)}%` }}
      />
    </div>
  );
}

export const inputClass =
  "h-8 rounded-md border border-line-strong bg-surface px-2.5 text-sm text-fg placeholder:text-faint transition-colors duration-150 hover:border-fg-soft focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-offset-0 focus-visible:outline-accent/40 disabled:cursor-not-allowed disabled:opacity-60";
