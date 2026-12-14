# whisper-rs: `set_abort_callback_safe` reads a capturing closure from the wrong memory

An upstream report and fix, ready to file at <https://codeberg.org/tazz4843/whisper-rs> (the GitHub repository is a mirror). Background: [ADR 0032](../../adr/0032-stt-engines-and-guards.md). Aftersight already works around the bug and does not need the upstream fix. The workaround stays correct after the fix.

## To file

1. **Issue.** Open an issue with the title and body below.
2. **Pull request.** Fork, then apply the patch to `master` and push it:

   ```sh
   git clone https://codeberg.org/<you>/whisper-rs.git && cd whisper-rs
   git checkout -b fix-abort-callback-trampoline
   git apply /path/to/AfterSight/docs/upstream/whisper-rs-abort-callback/fix.patch
   git submodule update --init --depth 1
   cargo +nightly test --lib     # upstream's unit tests need nightly (feature(test))
   ```

   Open the pull request with the PR text below, and reference the issue.
3. **Afterwards.** Delete this folder once both are filed.

`fix.patch` applies to upstream `master` at `129b982` (2026-03-14). There, `cargo +nightly test --lib` gives 11 passed. Without the one-line fix, both new tests fail. `cargo fmt --check` is clean. Clippy shows the same three warnings before and after.

---

## Issue

**Title:** `set_abort_callback_safe` casts `user_data` to the wrong type: capturing closures misbehave (random aborts, possible heap corruption)

**Body:**

`FullParams::set_abort_callback_safe` (src/whisper_params.rs, 0.16.0 and current `master`) boxes the closure twice: first as `Box<dyn FnMut() -> bool>`, then boxed again into a thin pointer. It passes a pointer to that `Box<dyn FnMut() -> bool>` as `abort_callback_user_data`.

The C callback, however, is `trampoline::<F>`, which casts `user_data` to `*mut F`, the closure's own type. For a closure that captures nothing this happens to work. For a capturing closure, the trampoline treats the box's fat pointer as the closure's captured state:
- it reads and writes the wrong memory;
- the callback returns arbitrary values, so whisper.cpp aborts at random;
- writes through the captured state can corrupt the heap.

What we saw with a closure capturing an `Arc` (checking a deadline):
- `full()` returned -6 or -8 at random, roughly one 100-clip run in four;
- once, the process was killed by SIGABRT.

`set_progress_callback_safe` does this correctly: it instantiates its trampoline as `trampoline::<Box<dyn FnMut(i32)>>`.

Minimal reproduction (no model needed): install a capturing closure, then call the installed C callback the way whisper.cpp would.

```rust
let calls = std::rc::Rc::new(std::cell::Cell::new(0_u32));
let seen = calls.clone();
let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
params.set_abort_callback_safe(move || { seen.set(seen.get() + 1); seen.get() >= 3 });
let callback = params.fp.abort_callback.unwrap(); // inside the crate's tests
let results: Vec<bool> =
    (0..3).map(|_| unsafe { callback(params.fp.abort_callback_user_data) }).collect();
// expected [false, false, true] and calls == 3; on master neither holds
```

Workaround for users: pass the closure already boxed. `F` is then `Box<dyn FnMut() -> bool>`, which matches what the trampoline is given:

```rust
let callback: Box<dyn FnMut() -> bool> = Box::new(move || deadline.expired());
params.set_abort_callback_safe(callback);
```

A smaller, separate observation: the boxed closure is never freed (`abort_callback_safe` is set to `None` and the raw pointer is not reclaimed). It leaks one allocation per call. The progress and segment callbacks follow the same pattern.

---

## Pull request

**Title:** Fix `set_abort_callback_safe` trampoline type (capturing closures were read from the wrong memory)

**Body:**

Fixes #<issue>.

`abort_callback_user_data` points at a `Box<dyn FnMut() -> bool>`, but the trampoline was instantiated for the closure type `F`. With a capturing closure, it read the closure's state from the box's fat pointer instead, giving random results and possible heap corruption.

This instantiates the trampoline for `Box<dyn FnMut() -> bool>`, as `set_progress_callback_safe` already does for its callback. The change is one line plus a comment.

Two regression tests in `whisper_params.rs` install capturing closures and call the C callback directly (no model needed):
- one has a counter that aborts on the third call;
- one has a larger capture, an array plus an index.

Both fail on `master` and pass with the fix. `cargo +nightly test --lib` gives 11 passed. Formatting is clean and clippy output is unchanged.

Existing callers that pass an already-boxed `Box<dyn FnMut() -> bool>`, the usual workaround, keep working.

The leak of the boxed closure (shared with the other `*_safe` callbacks) is left alone here.
