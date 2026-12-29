// The demo's Markdown preview.
//
// The document is not ours: its Markdown is parsed by marked (GFM — fenced
// code, nested lists, tables, emphasis; the page's own few rules used to take
// a fenced block for a line of inline code) and what comes out is sanitized by
// DOMPurify before it reaches the page, so a file cannot run script on this
// origin through an attribute, a link or raw HTML.
//
// Both libraries are vendored (vendor/, the versions docling-rag's web app
// pins — CI holds the copies to them) and loaded on the first call: the page
// costs nothing for them until the preview box is ticked, and nothing leaves
// the page.

let renderer = null;

function load() {
  renderer ??= Promise.all([import("./vendor/marked.esm.js"), import("./vendor/purify.es.js")]).then(
    ([{ Marked }, { default: purify }]) => {
      const esc = (t) =>
        t.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
      // A formula is shown as its source: Markdown would eat LaTeX's
      // backslashes and read `_` and `*` as emphasis. Pandoc's rule for the
      // single dollar keeps "$5 and $6" a sentence.
      const math = {
        name: "math",
        level: "inline",
        start: (src) => src.indexOf("$"),
        tokenizer(src) {
          const m =
            /^\$\$[\s\S]+?\$\$/.exec(src) || /^\$(?!\s)(?:[^$\\\n]|\\.)+?(?<!\s)\$(?!\d)/.exec(src);
          if (m) return { type: "math", raw: m[0], text: m[0] };
        },
        renderer: (token) => `<code class="math">${esc(token.text)}</code>`,
      };
      const md = new Marked({ gfm: true, breaks: false });
      md.use({
        extensions: [math],
        renderer: {
          // The placeholder docling writes for a picture it did not embed.
          html: (token) => (/^<!--\s*image\s*-->\s*$/.test(token.text) ? "<p><em>[image]</em></p>\n" : false),
        },
      });
      purify.addHook("afterSanitizeAttributes", (node) => {
        if (node.tagName === "A") {
          node.setAttribute("target", "_blank");
          node.setAttribute("rel", "noopener noreferrer");
        }
      });
      // HTML only, and of it nothing a document has no use for in a preview:
      // a form would send the reader to another site at a click, a style
      // sheet or attribute could dress the page up as something else.
      const policy = {
        USE_PROFILES: { html: true },
        FORBID_TAGS: ["form", "input", "button", "select", "textarea", "style"],
        FORBID_ATTR: ["style"],
      };
      return (text) => purify.sanitize(md.parse(text, { async: false }), policy);
    },
  );
  // A failed load (offline, a blocked file) is tried again on the next call.
  renderer.catch(() => { renderer = null; });
  return renderer;
}

/** Sanitized HTML for a Markdown document. */
export async function renderMarkdown(text) {
  return (await load())(text);
}
