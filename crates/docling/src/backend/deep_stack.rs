//! Stack for the walks that recurse once per nesting level of a document —
//! the HTML walks ([`super::html`], [`super::html_tree`]) and the lowering of
//! an item tree ([`super::tree_lower`]).
//!
//! Their depth is capped (`DOCLING_RS_MAX_HTML_DEPTH`, 2000 levels; the
//! lowering's own 256), but the caps count levels, and what a level costs
//! depends on the element: at 2000 nested `<b>` or `<ul>` the walk needs more
//! than the 2 MiB a spawned thread has — what the server and the Markdown
//! stream convert on — and a stack overflow aborts the process, past any
//! `catch_unwind`. So a document that nests deep gets a stack sized for it,
//! on the calling thread: a parsed page and an image resolver are not `Send`,
//! and the state a conversion keeps on its thread stays in reach. A document
//! of ordinary depth runs where it is.

/// Room a walk is assumed to have: nothing is allocated for less.
const SPARE: usize = if cfg!(debug_assertions) {
    1 << 20
} else {
    512 << 10
};

/// The most one walk is given. Only touched pages of it cost memory.
const MAX: usize = 256 << 20;

/// Run `walk`, which needs up to `levels * per_level` bytes of stack, where
/// that much is left — on a new stack segment when the thread is short.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn run<T>(levels: usize, per_level: usize, walk: impl FnOnce() -> T) -> T {
    let need = levels.saturating_mul(per_level).min(MAX);
    if need <= SPARE {
        return walk();
    }
    stacker::maybe_grow(need, need, walk)
}

/// wasm32 has the one stack its module was linked with.
#[cfg(target_arch = "wasm32")]
pub(super) fn run<T>(_levels: usize, _per_level: usize, walk: impl FnOnce() -> T) -> T {
    walk()
}
