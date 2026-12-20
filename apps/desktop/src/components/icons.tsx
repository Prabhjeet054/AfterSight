// Section icons, drawn for Aftersight on a 16-unit grid with one 1.5 stroke.
// They are decorative: every place that shows one also shows its label.

import type { ReactNode } from "react";

import type { View } from "../store";

function Svg({ children }: { readonly children: ReactNode }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 16 16"
      width="16"
      height="16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      className="shrink-0"
    >
      {children}
    </svg>
  );
}

const PATHS: Readonly<Record<View, ReactNode>> = {
  // A strip of film: two frames between sprocket rows.
  timeline: (
    <>
      <rect x="1.75" y="3" width="12.5" height="10" rx="1" />
      <path d="M1.75 5.5h12.5M1.75 10.5h12.5M8 5.5v5" />
    </>
  ),
  // A loupe.
  search: (
    <>
      <circle cx="7" cy="7" r="4.25" />
      <path d="M10.25 10.25 14 14" />
    </>
  ),
  // A closed shutter.
  privacy: (
    <>
      <circle cx="8" cy="8" r="6" />
      <path d="M8 2v4.5M14 8H9.5M8 14V9.5M2 8h4.5" />
    </>
  ),
  // A level trace.
  status: <path d="M1.5 9h3l1.75-4.5 3 8L11 9h3.5" />,
  // Two sliders.
  settings: (
    <>
      <path d="M2 5h12M2 11h12" />
      <circle cx="5.5" cy="5" r="1.75" fill="var(--color-rail)" />
      <circle cx="10.5" cy="11" r="1.75" fill="var(--color-rail)" />
    </>
  ),
  // Two voices.
  meetings: (
    <>
      <path d="M2 4.25A1.25 1.25 0 0 1 3.25 3h6.5A1.25 1.25 0 0 1 11 4.25v3.5A1.25 1.25 0 0 1 9.75 9H6l-2.5 2V9h-.25A1.25 1.25 0 0 1 2 7.75z" />
      <path d="M13 6.5h.75A.25.25 0 0 1 14 6.75v4a1.25 1.25 0 0 1-1.25 1.25h-.25V14L10 12H8" />
    </>
  ),
  // A question set to the record.
  ask: (
    <>
      <path d="M2.5 3.75A1.25 1.25 0 0 1 3.75 2.5h8.5a1.25 1.25 0 0 1 1.25 1.25v6.5a1.25 1.25 0 0 1-1.25 1.25H7L4 14v-2.5h-.25A1.25 1.25 0 0 1 2.5 10.25z" />
      <path d="M6.6 5.6a1.5 1.5 0 1 1 2.1 1.4c-.45.2-.7.55-.7 1v.25" />
      <path d="M8 9.75h.01" />
    </>
  ),
};

export function ViewIcon({ view }: { readonly view: View }) {
  return <Svg>{PATHS[view]}</Svg>;
}

export function ChevronIcon({ direction }: { readonly direction: "left" | "right" }) {
  return <Svg>{direction === "left" ? <path d="M10 3.5 5.5 8l4.5 4.5" /> : <path d="M6 3.5 10.5 8 6 12.5" />}</Svg>;
}

export function CloseIcon() {
  return (
    <Svg>
      <path d="M4 4l8 8M12 4l-8 8" />
    </Svg>
  );
}

/** A check mark sized to its text: inherits the current colour. */
export function CheckIcon({ size = 16 }: { readonly size?: number }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 16 16"
      width={size}
      height={size}
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      className="shrink-0"
    >
      <path d="M3.5 8.5 6.5 11.5 12.5 4.5" />
    </svg>
  );
}
