// Small shared pieces styled with Tailwind.

import { forwardRef, type ButtonHTMLAttributes, type ReactNode } from "react";

type Variant = "primary" | "secondary" | "danger" | "ghost";

const VARIANTS: Readonly<Record<Variant, string>> = {
  primary: "bg-teal-500 text-slate-950 hover:bg-teal-400 disabled:bg-teal-900 disabled:text-slate-400",
  secondary: "bg-slate-700 text-slate-100 hover:bg-slate-600 disabled:text-slate-500",
  danger: "bg-rose-600 text-white hover:bg-rose-500 disabled:bg-rose-900",
  ghost: "text-slate-300 hover:bg-slate-800 hover:text-slate-100",
};

export const Button = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & { readonly variant?: Variant }
>(function Button({ variant = "secondary", className = "", type = "button", ...props }, ref) {
  return (
    <button
      ref={ref}
      type={type}
      className={`rounded-md px-3 py-1.5 text-sm font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-teal-400 disabled:cursor-not-allowed ${VARIANTS[variant]} ${className}`}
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
    info: "border-slate-600 bg-slate-800/60 text-slate-200",
    warn: "border-amber-600/60 bg-amber-950/40 text-amber-100",
    error: "border-rose-600/60 bg-rose-950/40 text-rose-100",
    ok: "border-teal-600/60 bg-teal-950/40 text-teal-100",
  } as const;
  return (
    <div role={tone === "error" ? "alert" : "status"} className={`rounded-md border px-3 py-2 text-sm ${tones[tone]}`}>
      {children}
    </div>
  );
}

export function StatusDot({ state }: { readonly state: "recording" | "paused" | "degraded" | "faulted" }) {
  const colors = {
    recording: "bg-rose-500",
    paused: "bg-slate-400",
    degraded: "bg-amber-400",
    faulted: "bg-rose-700 ring-2 ring-rose-400",
  } as const;
  return <span aria-hidden="true" className={`inline-block size-2.5 rounded-full ${colors[state]}`} />;
}
