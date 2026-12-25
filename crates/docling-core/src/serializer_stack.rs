//! The stack the recursive serializers (HTML, Pandoc) run on (#1342).
//!
//! Both walks recurse once per item-tree level (an item renders its children
//! inside itself), and an XBRL instance nests thousands of levels deep — more
//! than a 2 MB thread stack holds — so they run on a thread of their own.
//! That thread used to reserve a fixed 256 MiB, and Linux charges a thread
//! stack's whole mapping against `RLIMIT_DATA` when it is created: under a
//! data limit of 256 MiB or less (`prlimit --data`, `ulimit -d`, a container
//! ulimit) the spawn failed and the `expect` panicked, even for a
//! one-paragraph document whose Markdown converted in 26 MB; under a larger
//! limit every conversion still spent 256 MiB of the allowance. The stack is
//! now sized from the document's measured nesting depth ([`tree_depth`]):
//! [`BASE`] — room for the walk's fixed frames and a formula at MathML's
//! [`crate::mathml`] nesting cap — plus [`PER_LEVEL`] per item level, capped
//! at the old 256 MiB. A spawn the OS refuses falls back to the calling
//! thread when the document is shallow and formula-free (a few KB of
//! stack), and otherwise panics naming what it needed and why.

// wasm32 renders on the caller's stack: the sizing is unused there.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use serde_json::Value;

/// Stack for everything but the item nesting: the serializer's own frames
/// and a formula converted to MathML at its nesting cap — measured by
/// `tests::budget_covers_measured_use` at 1.5 MB in a release build and 20 MB
/// in a debug one (unoptimized walker frames), so each profile gets about
/// four times its own.
const BASE: usize = if cfg!(debug_assertions) {
    80 << 20
} else {
    8 << 20
};

/// Stack per item-tree level: about 1 KB measured in either profile (one
/// `serialize` → `parts` → `serialize` round), sixteen times that for the
/// unprobed frames (the output value's recursive drop and serialization).
const PER_LEVEL: usize = 16 << 10;

/// The old fixed reservation, kept as the ceiling.
const MAX: usize = 256 << 20;

/// Depth the calling thread is trusted with when the dedicated thread cannot
/// be spawned: a spawned thread's 2 MiB default holds this many levels of a
/// formula-free tree (about 1 KB each) in either build profile.
const INLINE_DEPTH: usize = 16;

/// What sizes a walk's stack: the item tree's [`depth`](Self::depth) and
/// whether a formula (the MathML converter's own recursion) is in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub depth: usize,
    pub formulas: bool,
}

/// The deepest item-tree level reachable from the document's roots (`body`,
/// `furniture`) through `children` refs — what the recursive walks descend —
/// and whether any item on the way is a formula. Iterative, so measuring a
/// deep tree needs no stack itself; each item is counted once, so a
/// malformed cyclic JSON terminates.
pub(crate) fn tree_depth(json: &Value) -> Shape {
    let resolve = |cref: &str| -> Option<&Value> {
        let rest = cref.strip_prefix("#/")?;
        match rest.split_once('/') {
            None => json.get(rest),
            Some((bucket, idx)) => json.get(bucket)?.get(idx.parse::<usize>().ok()?),
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<(&Value, usize)> = ["body", "furniture"]
        .iter()
        .filter_map(|root| json.get(*root).map(|v| (v, 0)))
        .collect();
    let mut deepest = 0;
    let mut formulas = false;
    while let Some((item, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        formulas |= item.get("label").and_then(Value::as_str) == Some("formula");
        for cref in item
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("$ref").and_then(Value::as_str))
        {
            if seen.insert(cref) {
                if let Some(child) = resolve(cref) {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    Shape {
        depth: deepest,
        formulas,
    }
}

/// The stack a walk `depth` levels deep is given.
pub(crate) fn stack_size(depth: usize) -> usize {
    BASE.saturating_add(depth.saturating_mul(PER_LEVEL))
        .min(MAX)
}

/// Run `render` — a serializer walk over a tree of `shape` — on a thread
/// with a stack sized for it ([`stack_size`]). When the OS refuses the
/// thread (a data-size limit, a thread-count limit), a shallow formula-free
/// document renders on the calling thread instead; anything else panics
/// naming the size it needed, since the caller's stack could overflow (an
/// abort, not even a panic).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn run<T: Send>(name: &str, shape: Shape, render: impl FnOnce() -> T + Send) -> T {
    let Shape { depth, formulas } = shape;
    let size = stack_size(depth);
    let mut render = Some(render);
    let spawned = std::thread::scope(|scope| {
        let job = &mut render;
        let handle = std::thread::Builder::new()
            .name(name.into())
            .stack_size(size)
            .spawn_scoped(scope, move || (job.take().expect("render runs once"))());
        match handle {
            Ok(handle) => Ok(handle.join().unwrap_or_else(|panic| {
                std::panic::resume_unwind(panic);
            })),
            Err(e) => Err(e),
        }
    });
    match spawned {
        Ok(out) => out,
        Err(_) if depth <= INLINE_DEPTH && !formulas => (render.take().expect("render not run"))(),
        Err(e) => panic!(
            "spawn the {name} thread: this document nests {depth} levels deep and needs a \
             {} MiB stack, which the OS refused (a data-size or thread limit?): {e}",
            size >> 20
        ),
    }
}

/// wasm32-unknown-unknown has no threads (`spawn` fails): render on the
/// caller's stack.
#[cfg(target_arch = "wasm32")]
pub(crate) fn run<T: Send>(_name: &str, _shape: Shape, render: impl FnOnce() -> T + Send) -> T {
    render()
}

/// Test-only stack-use probe: the recursive walks call [`probe`] at every
/// level, and [`measure`] reports the deepest the stack got below its
/// starting point — what `budget_covers_measured_use` checks [`stack_size`]
/// against. Compiled out of every non-test build.
#[cfg(test)]
pub(crate) mod probe {
    use std::cell::Cell;

    thread_local! {
        static LOW: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    #[inline(never)]
    pub(crate) fn probe() {
        let marker = 0u8;
        let sp = std::hint::black_box(&marker) as *const u8 as usize;
        LOW.with(|low| low.set(low.get().min(sp)));
    }

    /// Bytes of stack `f` used below this frame.
    pub(crate) fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let marker = 0u8;
        let top = std::hint::black_box(&marker) as *const u8 as usize;
        LOW.with(|low| low.set(usize::MAX));
        let out = f();
        let low = LOW.with(Cell::get);
        (out, top.saturating_sub(low.min(top)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DoclingDocument, Node};

    /// `depth` groups nested inside one another around a paragraph (and,
    /// with `formula`, a formula at MathML's nesting cap).
    fn nested(depth: usize, formula: bool) -> DoclingDocument {
        let mut leaf = vec![Node::Paragraph {
            text: "Hello".into(),
        }];
        if formula {
            let n = 190;
            leaf.push(Node::Formula {
                latex: "x".to_string() + &"^{".repeat(n) + "y" + &"}".repeat(n),
                orig: String::new(),
                location: None,
            });
        }
        let mut node = leaf;
        for _ in 0..depth {
            node = vec![Node::Group {
                label: "unspecified".into(),
                name: None,
                layer: None,
                children: node,
            }];
        }
        let mut doc = DoclingDocument::new("t");
        doc.set_nodes(node);
        doc
    }

    #[test]
    fn depth_follows_the_item_tree() {
        let json = |doc: &DoclingDocument| crate::json::to_json_typed_tables(doc, false).0;
        let shallow = json(&nested(0, false));
        assert_eq!(
            tree_depth(&shallow),
            Shape {
                depth: 1,
                formulas: false
            }
        );
        assert_eq!(tree_depth(&json(&nested(40, false))).depth, 41);
        assert!(tree_depth(&json(&nested(3, true))).formulas);
        // A one-paragraph document reserves the base, not 256 MiB (#1342).
        assert_eq!(stack_size(tree_depth(&shallow).depth), BASE + PER_LEVEL);
        assert!(stack_size(1 << 30) == MAX);
    }

    #[test]
    fn cyclic_children_terminate() {
        let json = serde_json::json!({
            "body": {"self_ref": "#/body", "children": [{"$ref": "#/groups/0"}]},
            "groups": [{"self_ref": "#/groups/0", "children": [{"$ref": "#/groups/0"}]}]
        });
        assert_eq!(tree_depth(&json).depth, 1);
    }

    /// The budget holds what the walks actually use, in whichever profile
    /// the tests are built: a formula at MathML's cap (the base) and a deep
    /// tree (the per-level cost), each measured with the [`probe`] the
    /// recursive functions call.
    #[test]
    fn budget_covers_measured_use() {
        // The documents themselves are built and dropped recursively, so the
        // whole check runs on a stack as big as the old reservation.
        std::thread::Builder::new()
            .stack_size(MAX)
            .spawn(|| {
                for (depth, formula) in [(0, true), (400, false), (400, true)] {
                    let doc = nested(depth, formula);
                    let json = crate::json::to_json_typed_tables(&doc, false).0;
                    let need = stack_size(tree_depth(&json).depth);
                    let (html, used) = probe::measure(|| crate::html::render_html_inline(&doc));
                    assert!(html.contains("Hello"));
                    assert!(
                        used * 4 <= need,
                        "html, depth {depth}, formula {formula}: used {used} of {need}"
                    );
                    let (pandoc, used) = probe::measure(|| crate::pandoc::render_inline(&json));
                    assert!(pandoc.contains("Hello"));
                    assert!(
                        used * 4 <= need,
                        "pandoc, depth {depth}, formula {formula}: used {used} of {need}"
                    );
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The fix itself: a one-paragraph document's HTML and Pandoc exports
    /// reserve [`BASE`], not 256 MiB — the reported `prlimit --data=256MiB` run
    /// spawned this thread and panicked.
    #[test]
    fn shallow_documents_render() {
        let doc = nested(0, false);
        assert!(doc.export_to_html().contains("Hello"));
        assert!(doc.export_to_pandoc_json().contains("Hello"));
    }
}
