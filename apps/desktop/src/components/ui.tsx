// Small shared pieces styled with Tailwind.

import { forwardRef, type ButtonHTMLAttributes, type ReactNode } from "react";

type Variant = "primary" | "secondary" | "danger" | "ghost";

const VARIANTS: Readonly<Record<Variant, string>> = {
  primary: "bg-accent text-on-accent hover:bg-accent-hover disabled:opacity-50",
  secondary: "bg-control text-fg hover:bg-control-hover disabled:text-faint",
  danger: "bg-danger text-on-danger hover:bg-danger-hover disabled:opacity-50",
  ghost: "text-fg-soft hover:bg-raised hover:text-fg",
};

export const Button = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & { readonly variant?: Variant }
>(function Button({ variant = "secondary", className = "", type = "button", ...props }, ref) {
  return (
    <button
      ref={ref}
      type={type}
      className={`rounded-md px-3 py-1.5 text-sm font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent disabled:cursor-not-allowed ${VARIANTS[variant]} ${className}`}
      {...props}
    />
  );
});

export function Notice({
  tone = "info",
  children,
}: {
  readonly tone?: "info" | "warn" | "error" | "ok";
  readonly children: ReactNode;
}) {
  const tones = {
    info: "border-line-strong bg-raised text-fg",
    warn: "border-warn/50 bg-warn-tint text-warn-fg",
    error: "border-danger/50 bg-danger-tint text-danger-fg",
    ok: "border-ok/50 bg-ok-tint text-ok-fg",
  } as const;
  return (
    <div role={tone === "error" ? "alert" : "status"} className={`rounded-md border px-3 py-2 text-sm ${tones[tone]}`}>
      {children}
    </div>
  );
}

export function StatusDot({ state }: { readonly state: "recording" | "paused" | "degraded" | "faulted" }) {
  const colors = {
    recording: "bg-danger",
    paused: "bg-muted",
    degraded: "bg-warn",
    faulted: "bg-danger ring-2 ring-danger/40",
  } as const;
  return <span aria-hidden="true" className={`inline-block size-2.5 rounded-full ${colors[state]}`} />;
}

/** A key cap, for shortcut hints. */
export function Kbd({ children }: { readonly children: ReactNode }) {
  return (
    <kbd className="rounded border border-line-strong bg-raised px-1.5 py-0.5 font-sans text-[11px] text-muted">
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
    <section aria-labelledby={id} className="flex flex-col gap-3 border-b border-line pb-6 last:border-b-0">
      <div>
        <h2 id={id} className="font-medium text-fg">
          {title}
        </h2>
        {description !== undefined && <p className="mt-1 text-sm text-muted">{description}</p>}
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
      className="h-2 w-full overflow-hidden rounded-full bg-control"
    >
      <div className={`h-full ${tone}`} style={{ width: `${(ratio * 100).toFixed(2)}%` }} />
    </div>
  );
}

export const inputClass =
  "rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg placeholder:text-faint focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-accent";
