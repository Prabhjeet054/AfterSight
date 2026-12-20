# Aftersight desktop: design system

Aftersight keeps what you have seen as frames. The interface is a
photographer's **contact sheet**: the recording is film, and you look over it,
mark a frame, and enlarge it. The world lends type, palette, and one
signature move. Navigation, controls, and dialogs stay standard macOS-style
web components.

## Scene and theme

People open Aftersight briefly, many times a day, to find something they saw
on this Mac, in any light. The app follows the system scheme:

- **Dark: the darkroom.** Warm graphite grounds (`#141210` canvas, `#0e0d0b`
  rail), never blue-black.
- **Light: the print.** Neutral photo-paper white (`#f3f2f0` canvas, `#ffffff`
  surfaces), never cream.
- **The film stays dark in both** (`--as-film`), as on a real contact sheet.

## Colour

Restrained, with colour doing jobs only:

| Role | Token | Use |
| --- | --- | --- |
| Film-stock amber | `accent` | Primary action, current selection, the timeline playhead, the current step |
| Record red | `danger` | The live record light and destructive actions only |
| Warn / ok | `warn`, `ok` | State notices and meters |
| Edge print | `edge`, `edge-dim` | Numbers printed on the film; only on `film` grounds |
| App series | `PALETTE` in `src/lib/timeline.ts` | Ten dye-print hues per app. None is amber |

Every text pair meets WCAG AA (4.5:1) in both schemes. The Playwright axe
suite (`e2e/a11y.spec.ts`, `e2e/phase1-a11y.spec.ts`) enforces it. Never put
`edge-dim` text on a light ground.

## Type

- **Archivo** (variable, OFL, self-hosted through `@fontsource-variable`).
  The width axis is the voice: `h1` at `font-stretch: 78%`, `h2`/`h3` at 84%,
  body at 100%. Page titles are 26px, section titles 17px, subsections 15px,
  body 14px, and onboarding titles 34px.
- **JetBrains Mono** only for data: timecodes, frame numbers, digests,
  captured text, and key caps. It is never used as decoration.
- Tabular numerals everywhere.

## Shape and depth

- Prints are cut square. Radii are xs 1px, sm 2px, md 3px (controls), lg 5px
  (cards, dialogs), and xl 7px (the command palette).
- Elevation is declared once: a hairline border on surfaces, and
  `shadow-overlay` only on overlays (dialogs, palette, enlargements).

## Signature move: the contact sheet

- `.film-strip` draws the film: a dark base with sprocket rows along both
  edges. It is used for the timeline filmstrip, the meeting "Screen" strip,
  and the onboarding step column.
- `[data-edge]` with `.edge-print` puts a frame number and an `HH:MM:SS`
  timecode on the film's edge. It is CSS-drawn, so it stays out of the button
  names, which already say the time and app in words.
- **The mark** is amber. It is the outline on the selected frame, the capped
  timeline playhead, and the current onboarding step.
- **The enlargement** is the timeline preview, which sits on the film ground.

## Components

All components live in `src/components/ui.tsx`. Screens do not restyle them.

- `Button` has four variants. Its height is 8 (32px), and it has hover,
  active, focus-visible, and disabled states. Use `primary` for one action per
  view, `secondary` for row actions, `danger` for deletion, and `ghost` for
  tertiary actions.
- `Notice` has a full border, a tint, and a leading state dot.
- `inputClass` fields have an amber focus ring.
- Icons come from `src/components/icons.tsx`. They are drawn on a 16-unit grid
  with a 1.5 stroke. Never use glyphs or emoji as icons.

## Motion

Transitions take 150–200 ms with an ease-out curve, and they show a change of
state only. The one loop is the record light breathing while capture is live.
`prefers-reduced-motion` turns all of it off.
