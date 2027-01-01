//! A scriptable Rust guest lens for the TP2-17 host API tests.
//!
//! Built like `hello_lens.rs`: `rustc --target wasm32-unknown-unknown`, then
//! `wit-component` against `lenses/wit`, with the canonical ABI by hand. It
//! is a test fixture, never shipped.
//!
//! `manual("steps", args)` runs steps of five arguments each:
//! `[call, expect, a, b, c]`. `expect` is an error name (`not-granted`), or
//! - `ok`: success, and for a read at least one record;
//! - `empty`: success with no record.
//!
//! The lens returns `err` at the first step that answers otherwise, or when
//! a returned record is not marked untrusted. Text arguments may be `$last`
//! (the text of the last frame, answer or response) or `$all` (every text
//! received so far, one per line).

#![no_std]
#![allow(unsafe_code, clippy::missing_safety_doc)]

use core::ptr::{addr_of, addr_of_mut};

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

type P = *const u8;

#[link(wasm_import_module = "aftersight:lens/query@0.1.0")]
extern "C" {
    #[link_name = "search"]
    fn q_search(
        q: P,
        q_len: usize,
        range: i32,
        from: i64,
        to: i64,
        app: i32,
        app_ptr: P,
        app_len: usize,
        limit: i32,
        ret: *mut u8,
    );
    #[link_name = "get-frame-text"]
    fn q_frame(id: i64, ret: *mut u8);
    #[link_name = "get-transcript"]
    fn q_transcript(meeting: i64, after: i32, after_id: i64, ret: *mut u8);
    #[link_name = "list-meetings"]
    fn q_meetings(from: i64, to: i64, ret: *mut u8);
    #[link_name = "list-entities"]
    fn q_entities(
        kind: i32,
        kind_ptr: P,
        kind_len: usize,
        prefix: i32,
        prefix_ptr: P,
        prefix_len: usize,
        limit: i32,
        ret: *mut u8,
    );
    #[link_name = "list-episodes"]
    fn q_episodes(from: i64, to: i64, ret: *mut u8);
}

#[link(wasm_import_module = "aftersight:lens/storage@0.1.0")]
extern "C" {
    #[link_name = "get"]
    fn s_get(key: P, key_len: usize, ret: *mut u8);
    #[link_name = "put"]
    fn s_put(key: P, key_len: usize, val: P, val_len: usize, src: P, src_len: usize, ret: *mut u8);
    #[link_name = "delete"]
    fn s_delete(key: P, key_len: usize, ret: *mut u8);
    #[link_name = "list"]
    fn s_list(prefix: P, prefix_len: usize, ret: *mut u8);
}

#[link(wasm_import_module = "aftersight:lens/suggest@0.1.0")]
extern "C" {
    #[link_name = "emit"]
    fn suggest(t: P, t_len: usize, b: P, b_len: usize, src: P, src_len: usize, ret: *mut u8);
}

#[link(wasm_import_module = "aftersight:lens/egress@0.1.0")]
extern "C" {
    #[link_name = "request"]
    fn egress(
        host: P,
        host_len: usize,
        method: i32,
        path: P,
        path_len: usize,
        headers: P,
        headers_len: usize,
        body: i32,
        body_ptr: P,
        body_len: usize,
        ret: *mut u8,
    );
}

#[link(wasm_import_module = "aftersight:lens/llm@0.1.0")]
extern "C" {
    #[link_name = "ask"]
    fn llm(q: P, q_len: usize, range: i32, from: i64, to: i64, ret: *mut u8);
}

const ARENA_LEN: usize = 1 << 19;
const ALL_LEN: usize = 1 << 15;
const FROM: i64 = 0;
const TO: i64 = 4_000_000_000_000;

static mut ARENA: [u64; ARENA_LEN / 8] = [0; ARENA_LEN / 8];
static mut NEXT: usize = 0;
static mut ALL: [u8; ALL_LEN] = [0; ALL_LEN];
static mut ALL_USED: usize = 0;
static mut LAST: &[u8] = b"";
static mut RET: [u64; 8] = [0; 8];
static mut SOURCE: [u64; 2] = [0; 2];
static mut OUT: [u32; 3] = [0; 3];
/// Records received by the current step.
static mut COUNT: usize = 0;
/// A record arrived without `untrusted: true`.
static mut TRUSTED: bool = false;

#[no_mangle]
pub unsafe extern "C" fn cabi_realloc(_: *mut u8, _: usize, align: usize, len: usize) -> *mut u8 {
    let start = (NEXT + align - 1) & !(align - 1);
    if start + len > ARENA_LEN {
        core::arch::wasm32::unreachable();
    }
    NEXT = start + len;
    addr_of_mut!(ARENA).cast::<u8>().add(start)
}

unsafe fn ret() -> *mut u8 {
    addr_of_mut!(RET).cast::<u8>()
}

unsafe fn word(at: P, off: usize) -> usize {
    *at.add(off).cast::<u32>() as usize
}

/// The string or byte list whose `(ptr, len)` is at `at + off`.
unsafe fn text(at: P, off: usize) -> &'static [u8] {
    match word(at, off + 4) {
        0 => b"",
        len => core::slice::from_raw_parts(word(at, off) as P, len),
    }
}

unsafe fn keep(bytes: &'static [u8]) {
    LAST = bytes;
    let room = ALL_LEN - ALL_USED;
    if bytes.len() + 1 > room {
        core::arch::wasm32::unreachable();
    }
    let all = addr_of_mut!(ALL).cast::<u8>().add(ALL_USED);
    core::ptr::copy_nonoverlapping(bytes.as_ptr(), all, bytes.len());
    *all.add(bytes.len()) = b'\n';
    ALL_USED += bytes.len() + 1;
}

/// -1 for `ok`, else the `error` case, whose byte is at `off`.
unsafe fn outcome(off: usize) -> i32 {
    if *ret() == 0 {
        -1
    } else {
        i32::from(*ret().add(off))
    }
}

/// Keeps the texts of a `result<list<record>, error>`.
unsafe fn records(size: usize, untrusted: usize, texts: &[usize]) -> i32 {
    let code = outcome(4);
    if code == -1 {
        let list = word(ret(), 4) as P;
        for n in 0..word(ret(), 8) {
            let record = list.add(n * size);
            for off in texts {
                keep(text(record, *off));
            }
            COUNT += 1;
            TRUSTED |= *record.add(untrusted) != 1;
        }
    }
    code
}

/// Keeps the value of a `result<option<string or bytes>, error>`.
unsafe fn optional() -> i32 {
    let code = outcome(4);
    if code == -1 && *ret().add(4) == 1 {
        keep(text(ret(), 8));
        COUNT += 1;
    }
    code
}

fn number(digits: &[u8]) -> i64 {
    digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0'))
}

/// `F12` as a one-element `list<source-ref>`; empty for no source.
unsafe fn source(code: &[u8]) -> (P, usize) {
    let area = addr_of_mut!(SOURCE).cast::<u8>();
    if code.is_empty() {
        return (area, 0);
    }
    *area = match code[0] {
        b'F' => 0,
        b'T' => 1,
        b'N' => 2,
        _ => 3,
    };
    *area.add(8).cast::<i64>() = number(&code[1..]);
    (area, 1)
}

unsafe fn resolve(arg: &'static [u8]) -> &'static [u8] {
    match arg {
        b"$last" => LAST,
        b"$all" => core::slice::from_raw_parts(addr_of!(ALL).cast::<u8>(), ALL_USED),
        _ => arg,
    }
}

/// Runs one call. Returns its outcome, and whether `ok` needs a record.
unsafe fn call(name: &[u8], a: &'static [u8], b: &'static [u8], c: &'static [u8]) -> (i32, bool) {
    let r = ret();
    let (al, bl) = (a.len(), b.len());
    let (a, b) = (a.as_ptr(), b.as_ptr());
    match name {
        b"query.search" => {
            q_search(a, al, 0, 0, 0, 0, a, 0, 0, r);
            (records(56, 48, &[36]), true)
        }
        b"query.get-frame-text" => {
            q_frame(number(core::slice::from_raw_parts(a, al)), r);
            (optional(), true)
        }
        b"query.get-transcript" => {
            q_transcript(number(core::slice::from_raw_parts(a, al)), 0, 0, r);
            (records(48, 40, &[24, 32]), true)
        }
        b"query.list-meetings" => {
            q_meetings(FROM, TO, r);
            // Title and app are options; an absent one is an empty string.
            (records(64, 56, &[36, 48]), true)
        }
        b"query.list-entities" => {
            q_entities(i32::from(al > 0), a, al, 0, a, 0, 0, r);
            (records(48, 44, &[8, 16]), true)
        }
        b"query.list-episodes" => {
            q_episodes(FROM, TO, r);
            (records(48, 40, &[24]), true)
        }
        b"storage.get" => {
            s_get(a, al, r);
            (optional(), true)
        }
        b"storage.put" => {
            let (src, n) = source(c);
            s_put(a, al, b, bl, src, n, r);
            (outcome(1), false)
        }
        b"storage.delete" => {
            s_delete(a, al, r);
            (outcome(1), false)
        }
        b"storage.list" => {
            s_list(a, al, r);
            let code = outcome(4);
            if code == -1 {
                COUNT += word(r, 8);
            }
            (code, true)
        }
        b"suggest.emit" => {
            let (src, n) = source(c);
            let title = b"Probe";
            suggest(title.as_ptr(), title.len(), a, al, src, n, r);
            (outcome(8), false)
        }
        b"egress.request" => {
            let path = b"/v1/hook";
            // No headers; even an empty list needs an aligned pointer.
            let (none, _) = source(b"");
            egress(a, al, 1, path.as_ptr(), path.len(), none, 0, 1, b, bl, r);
            let code = outcome(4);
            if code == -1 {
                keep(text(r, 16));
                COUNT += 1;
                TRUSTED |= *r.add(24) != 1;
            }
            (code, true)
        }
        b"llm.ask" => {
            llm(a, al, 0, 0, 0, r);
            let code = outcome(4);
            if code == -1 {
                keep(text(r, 4));
                COUNT += 1;
                TRUSTED |= *r.add(20) != 1;
            }
            (code, true)
        }
        _ => (i32::MAX, false),
    }
}

const ERRORS: [&[u8]; 7] = [
    b"not-granted",
    b"invalid-input",
    b"too-large",
    b"quota-exceeded",
    b"rate-limited",
    b"unavailable",
    b"deadline",
];

unsafe fn step(args: P, at: usize) -> bool {
    let arg = |n: usize| text(args, (at + n) * 8);
    COUNT = 0;
    let (code, reads) = call(arg(0), resolve(arg(2)), resolve(arg(3)), arg(4));
    if TRUSTED {
        return false;
    }
    match arg(1) {
        b"ok" => code == -1 && (!reads || COUNT > 0),
        b"empty" => code == -1 && reads && COUNT == 0,
        name => ERRORS.iter().position(|e| *e == name).map_or(false, |n| code == n as i32),
    }
}

unsafe fn finish(failed: bool) -> *mut u8 {
    let text = b"step failed";
    let out = addr_of_mut!(OUT);
    *out = [u32::from(failed), text.as_ptr() as u32, text.len() as u32];
    out.cast()
}

#[no_mangle]
pub unsafe extern "C" fn handle(disc: i32, cmd: i64, len: i32, args: i32, count: i32) -> *mut u8 {
    // Case 3 is manual(manual-invocation { command, args }).
    let count = count as usize;
    if disc != 3
        || core::slice::from_raw_parts(cmd as u32 as P, len as usize) != b"steps"
        || count == 0
        || count % 5 != 0
    {
        return finish(true);
    }
    let mut at = 0;
    while at < count {
        if !step(args as u32 as P, at) {
            return finish(true);
        }
        at += 5;
    }
    finish(false)
}
