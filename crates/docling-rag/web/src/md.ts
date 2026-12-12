// Markdown from converted documents is untrusted: rendered with marked,
// then sanitized with DOMPurify, and links open in a new tab. Remote images
// are dropped by the page's CSP (img-src 'self' data:), so viewing a
// document never makes the browser call out.

import DOMPurify from "dompurify";
import { marked } from "marked";

marked.setOptions({ gfm: true, breaks: false });

DOMPurify.addHook("afterSanitizeAttributes", (node) => {
  if (node.tagName === "A") {
    node.setAttribute("target", "_blank");
    node.setAttribute("rel", "noopener noreferrer");
  }
});

export function renderMarkdown(md: string): string {
  const html = marked.parse(md, { async: false }) as string;
  return DOMPurify.sanitize(html, { USE_PROFILES: { html: true } });
}

/** An answer's `[n]` citations as clickable chips (`data-cite="n"`). */
export function renderAnswer(md: string): string {
  const html = renderMarkdown(md);
  return html.replace(
    /\[(\d{1,3})\]/g,
    (_, n) => `<button type="button" class="cite" data-cite="${n}">${n}</button>`,
  );
}
