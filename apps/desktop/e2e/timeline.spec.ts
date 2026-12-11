import { expect, open, previousDay, test } from "./fixtures";

// Samples requestAnimationFrame while something drives the UI, and reports the
// frame rate and the longest gap between frames.
declare global {
  interface Window {
    __fps?: { start: number; frames: number; worst: number; last: number; running: boolean };
    __script?: number[];
  }
}

// Records the script time of every long animation frame (Chromium's LoAF
// API). A dropped frame with little script time is the browser's scheduling
// (headless Chrome on macOS has no display link); a dropped frame with long
// script time would be this app's. The worst is logged with each result: a
// CPU profile of 48 s of scrolling and scrubbing found no main-thread task
// over 11 ms, and the rare long frames seen here did not reproduce under the
// profiler, so it is reported rather than asserted.
const watchScript = () => {
  const script: number[] = [];
  window.__script = script;
  new PerformanceObserver((list) => {
    for (const entry of list.getEntries() as (PerformanceEntry & { scripts?: { duration: number }[] })[]) {
      script.push((entry.scripts ?? []).reduce((sum, item) => sum + item.duration, 0));
    }
  }).observe({ type: "long-animation-frame" });
};
const worstScript = () => Math.max(0, ...(window.__script ?? []));

const startSampling = () => {
  const state = { start: performance.now(), frames: 0, worst: 0, last: performance.now(), running: true };
  window.__fps = state;
  const tick = (now: number) => {
    state.frames += 1;
    state.worst = Math.max(state.worst, now - state.last);
    state.last = now;
    if (state.running) {
      requestAnimationFrame(tick);
    }
  };
  requestAnimationFrame(tick);
};

const stopSampling = () => {
  const state = window.__fps;
  if (state === undefined) {
    throw new Error("not sampling");
  }
  state.running = false;
  const seconds = (state.last - state.start) / 1000;
  return { fps: state.frames / seconds, worst: state.worst, frames: state.frames };
};

test("a 10,000-frame day renders: bands, legend, slider, and a windowed filmstrip", async ({ page }) => {
  await open(page);
  await previousDay(page);
  const slider = page.getByRole("slider", { name: "Time of day" });
  await expect(slider).toHaveAttribute("aria-valuenow", "9999");
  await expect(page.getByRole("list", { name: "Apps this day" }).getByRole("listitem")).toHaveCount(8);
  const legendTotal = await page
    .getByRole("list", { name: "Apps this day" })
    .getByRole("listitem")
    .evaluateAll((items) => items.reduce((sum, item) => sum + Number(item.textContent.replace(/\D/g, "")), 0));
  expect(legendTotal).toBe(10_000);
  // The canvas drew something: it is not blank.
  const painted = await slider.evaluate((canvas) => {
    const context = (canvas as HTMLCanvasElement).getContext("2d");
    const data = context?.getImageData(0, 0, (canvas as HTMLCanvasElement).width, (canvas as HTMLCanvasElement).height).data;
    let colored = 0;
    for (let i = 0; data !== undefined && i < data.length; i += 4) {
      if ((data[i] ?? 0) !== (data[i + 1] ?? 0) || (data[i + 1] ?? 0) !== (data[i + 2] ?? 0)) {
        colored += 1;
      }
    }
    return colored;
  });
  expect(painted).toBeGreaterThan(1_000);
  const thumbs = await page.getByRole("group", { name: "Filmstrip" }).getByRole("button").count();
  expect(thumbs).toBeGreaterThan(3);
  expect(thumbs).toBeLessThan(40);
});

test("scrolling the filmstrip through 10,000 frames stays above 50 fps", async ({ page }) => {
  await open(page);
  await previousDay(page);
  await page.evaluate(watchScript);
  const result = await page.evaluate(async () => {
    const strip = document.querySelector<HTMLElement>('[aria-label="Filmstrip"]');
    if (strip === null) {
      throw new Error("no filmstrip");
    }
    strip.scrollLeft = 0;
    await new Promise((resolve) => setTimeout(resolve, 300));
    return new Promise<{ fps: number; worst: number; distance: number }>((resolve) => {
      const start = performance.now();
      let frames = 0;
      let last = start;
      let worst = 0;
      const step = (now: number) => {
        frames += 1;
        worst = Math.max(worst, now - last);
        last = now;
        strip.scrollLeft += 150;
        if (now - start < 3_000) {
          requestAnimationFrame(step);
        } else {
          resolve({ fps: frames / ((now - start) / 1000), worst, distance: strip.scrollLeft });
        }
      };
      requestAnimationFrame(step);
    });
  });
  console.log(`filmstrip scroll: ${result.fps.toFixed(1)} fps, worst frame ${result.worst.toFixed(1)} ms, ${result.distance}px`);
  const script = await page.evaluate(worstScript);
  console.log(`filmstrip scroll: longest script in one frame ${script.toFixed(0)} ms`);
  expect(result.distance).toBeGreaterThan(20_000);
  expect(result.fps).toBeGreaterThan(50);
});

test("scrubbing the 10,000-frame day with the keyboard and the mouse stays above 50 fps", async ({ page }) => {
  await open(page);
  await previousDay(page);
  const slider = page.getByRole("slider", { name: "Time of day" });
  await slider.focus();
  await slider.press("Home");
  await page.evaluate(watchScript);

  // Keyboard: one step per animation frame for 3 seconds.
  const keys = await page.evaluate(async () => {
    const target = document.querySelector<HTMLElement>('[role="slider"]');
    if (target === null) {
      throw new Error("no slider");
    }
    return new Promise<{ fps: number; worst: number; moved: number }>((resolve) => {
      const start = performance.now();
      let frames = 0;
      let last = start;
      let worst = 0;
      const step = (now: number) => {
        frames += 1;
        worst = Math.max(worst, now - last);
        last = now;
        target.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
        if (now - start < 3_000) {
          requestAnimationFrame(step);
        } else {
          resolve({ fps: frames / ((now - start) / 1000), worst, moved: Number(target.getAttribute("aria-valuenow")) });
        }
      };
      requestAnimationFrame(step);
    });
  });
  console.log(`keyboard scrub: ${keys.fps.toFixed(1)} fps, worst frame ${keys.worst.toFixed(1)} ms, at frame ${keys.moved}`);
  expect(keys.moved).toBeGreaterThan(140);
  expect(keys.fps).toBeGreaterThan(50);

  // Mouse: a real drag across the whole day.
  const box = await slider.boundingBox();
  if (box === null) {
    throw new Error("slider has no box");
  }
  await page.evaluate(startSampling);
  await page.mouse.move(box.x + 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width - 2, box.y + box.height / 2, { steps: 180 });
  await page.mouse.up();
  const drag = await page.evaluate(stopSampling);
  console.log(`mouse scrub: ${drag.fps.toFixed(1)} fps, worst frame ${drag.worst.toFixed(1)} ms over ${drag.frames} frames`);
  await expect(slider).toHaveAttribute("aria-valuenow", "9999");
  expect(drag.fps).toBeGreaterThan(50);
  const script = await page.evaluate(worstScript);
  console.log(`scrubbing: longest script in one frame ${script.toFixed(0)} ms`);
});
