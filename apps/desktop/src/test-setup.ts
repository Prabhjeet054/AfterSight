// happy-dom does no layout, so every element measures 0 × 0 and virtual lists
// would render no rows. Scroll containers (an `overflow-*` class) report a
// fixed viewport instead, as a browser would after layout.

const VIEWPORT = { width: 800, height: 600 } as const;

function scrolls(element: Element): boolean {
  return /\boverflow-(auto|y-auto|x-auto|scroll)\b/.test(element.getAttribute("class") ?? "");
}

Object.defineProperty(HTMLElement.prototype, "clientHeight", {
  configurable: true,
  get(this: HTMLElement) {
    return scrolls(this) ? VIEWPORT.height : 0;
  },
});

Object.defineProperty(HTMLElement.prototype, "clientWidth", {
  configurable: true,
  get(this: HTMLElement) {
    return scrolls(this) ? VIEWPORT.width : 0;
  },
});
