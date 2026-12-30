//! A Rust guest lens for the TP2-15 host tests.
//!
//! The tests compile it with `rustc --target wasm32-unknown-unknown` and turn
//! it into a component with `wit-component` against `lenses/wit`. It uses
//! the canonical ABI by hand (no `wit-bindgen`), so it needs nothing outside
//! `core`. It is a test fixture, never shipped.
//!
//! `manual(command)` selects what it does:
//! - `hello`: reads frame 5's text and emits a suggestion citing frame 5.
//! - `alloc`: grows memory by 200 MiB.
//! - `spin`: loops forever.
//! - `emit-many`: reads frame 5, then tries to emit 10,000 suggestions
//!   citing it, stopping at the first refusal; returns `ok`.
//! - `clock`: returns `err` unless two `now-coarse` calls agree.
//! - `trap`: executes `unreachable`.
//!
//! Any other event or command returns `err("unknown")`.

#![no_std]
#![allow(unsafe_code, clippy::missing_safety_doc)]

use core::ptr::addr_of_mut;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

#[link(wasm_import_module = "aftersight:lens/query@0.1.0")]
extern "C" {
    #[link_name = "get-frame-text"]
    fn get_frame_text(id: i64, ret: *mut u8);
}

#[link(wasm_import_module = "aftersight:lens/suggest@0.1.0")]
extern "C" {
    #[link_name = "emit"]
    fn emit(
        title: *const u8,
        title_len: usize,
        body: *const u8,
        body_len: usize,
        sources: *const u8,
        sources_len: usize,
        ret: *mut u8,
    );
}

#[link(wasm_import_module = "aftersight:lens/clock@0.1.0")]
extern "C" {
    #[link_name = "now-coarse"]
    fn now_coarse() -> i64;
}

/// A bump allocator over a static arena; the host writes strings here.
static mut ARENA: [u8; 1 << 16] = [0; 1 << 16];
static mut NEXT: usize = 0;

#[no_mangle]
pub unsafe extern "C" fn cabi_realloc(
    _old: *mut u8,
    _old_len: usize,
    align: usize,
    len: usize,
) -> *mut u8 {
    let start = (NEXT + align - 1) & !(align - 1);
    if start + len > (1 << 16) {
        core::arch::wasm32::unreachable();
    }
    NEXT = start + len;
    addr_of_mut!(ARENA).cast::<u8>().add(start)
}

#[repr(C, align(8))]
struct RetArea([u8; 16]);

static mut RET: RetArea = RetArea([0; 16]);
static mut CALL: RetArea = RetArea([0; 16]);

/// `[frame(5)]`: discriminant 0 at offset 0, the s64 at offset 8.
#[repr(C, align(8))]
struct Source([u8; 16]);
static FRAME_5: Source = Source([0, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0]);

const UNKNOWN: &[u8] = b"unknown";

unsafe fn ok() -> *mut u8 {
    let ret = addr_of_mut!(RET.0).cast::<u8>();
    *ret = 0;
    ret
}

unsafe fn err(text: *const u8, len: usize) -> *mut u8 {
    let ret = addr_of_mut!(RET.0).cast::<u8>();
    *ret = 1;
    *ret.add(4).cast::<u32>() = text as u32;
    *ret.add(8).cast::<u32>() = len as u32;
    ret
}

/// Emits one suggestion with `body`, citing frame 5; true when accepted.
unsafe fn emit_one(body: *const u8, body_len: usize) -> bool {
    let call = addr_of_mut!(CALL.0).cast::<u8>();
    let title = b"hello";
    emit(title.as_ptr(), title.len(), body, body_len, FRAME_5.0.as_ptr(), 1, call);
    *call == 0
}

unsafe fn hello() -> *mut u8 {
    let call = addr_of_mut!(CALL.0).cast::<u8>();
    get_frame_text(5, call);
    // ok(some(text)): result tag 0, option tag 1 at 4, string at 8 and 12.
    if *call != 0 || *call.add(4) != 1 {
        return err(UNKNOWN.as_ptr(), UNKNOWN.len());
    }
    let text = *call.add(8).cast::<u32>() as *const u8;
    let len = *call.add(12).cast::<u32>() as usize;
    if emit_one(text, len) {
        ok()
    } else {
        err(UNKNOWN.as_ptr(), UNKNOWN.len())
    }
}

#[no_mangle]
pub unsafe extern "C" fn handle(disc: i32, p1: i64, p2: i32, _args: i32, _args_len: i32) -> *mut u8 {
    // Case 3 is manual(manual-invocation { command, args }).
    if disc != 3 {
        return err(UNKNOWN.as_ptr(), UNKNOWN.len());
    }
    let command = core::slice::from_raw_parts(p1 as u32 as *const u8, p2 as usize);
    match command {
        b"hello" => hello(),
        b"alloc" => {
            if core::arch::wasm32::memory_grow(0, 3_200) == usize::MAX {
                return err(UNKNOWN.as_ptr(), UNKNOWN.len());
            }
            ok()
        }
        b"spin" => loop {
            core::hint::black_box(());
        },
        b"emit-many" => {
            let call = addr_of_mut!(CALL.0).cast::<u8>();
            get_frame_text(5, call);
            let body = b"x";
            let mut tried = 0;
            while tried < 10_000 && emit_one(body.as_ptr(), body.len()) {
                tried += 1;
            }
            ok()
        }
        b"trap" => core::arch::wasm32::unreachable(),
        b"clock" => {
            if now_coarse() == now_coarse() {
                ok()
            } else {
                err(UNKNOWN.as_ptr(), UNKNOWN.len())
            }
        }
        _ => err(UNKNOWN.as_ptr(), UNKNOWN.len()),
    }
}
