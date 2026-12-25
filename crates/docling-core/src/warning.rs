//! The one channel library code warns through (#1432).
//!
//! A conversion that degrades — an option value it cannot parse, an
//! enrichment model that failed to load, a mislabelled file converted as its
//! content — says so in one line. Library code used to `eprintln!` those
//! lines unconditionally, so an embedder (a server logging through
//! `tracing`, a GUI, the wasm build, which has no stderr) could neither
//! route nor silence them. [`warning!`](crate::warning!) writes them
//! through a process-wide sink instead: stderr until a caller installs
//! another with [`set_sink`], nowhere after [`silence`].
//!
//! It is for user-facing degradation notices only; quiet diagnostics stay
//! on [`crate::debug_log!`], and what a caller must be able to act on per
//! conversion belongs on the result (`ConversionResult::errors`,
//! [`crate::Notice`]) — the warning is the line a person reads.

use std::sync::{Arc, RwLock};

/// Where [`warn`] sends a line: the formatted message, without a trailing
/// newline.
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

/// `None` = the default, stderr; `Some` = the installed sink.
static SINK: RwLock<Option<Sink>> = RwLock::new(None);

/// Send warnings to `sink` instead of stderr, process-wide — every crate of
/// the workspace that warns through [`warning!`](crate::warning!) included.
/// The sink may be called from any thread, conversions run in parallel.
pub fn set_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    *SINK.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(sink));
}

/// Drop every warning (a sink that ignores them).
pub fn silence() {
    set_sink(|_| {});
}

/// Back to the default: each warning on its own stderr line.
pub fn reset_sink() {
    *SINK.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Write `message` through the installed sink, or to stderr when none is.
/// The sink is cloned out of the lock before it runs, so a sink that warns
/// itself, or installs another, does not deadlock.
pub fn warn(message: &str) {
    let sink = SINK.read().unwrap_or_else(|e| e.into_inner()).clone();
    match sink {
        Some(sink) => sink(message),
        None => eprintln!("{message}"),
    }
}

/// `eprintln!`'s replacement in library code (#1432): formats like it and
/// hands the line to [`warning::warn`](warn), which an embedder routes with
/// [`warning::set_sink`](set_sink).
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => {
        $crate::warning::warn(&::std::format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn an_installed_sink_receives_the_formatted_line() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let into = seen.clone();
        set_sink(move |m| into.lock().unwrap().push(m.to_string()));
        crate::warning!("docling: {} is {}", "x", 3);
        reset_sink();
        // Other tests may warn on other threads while the sink is installed:
        // look for this line, not at the count.
        assert!(seen.lock().unwrap().iter().any(|m| m == "docling: x is 3"));
    }
}
