// Sherwood's additions to htmx (`Site::htmx`).

// What a browser should handle as it would without htmx: a download, one of
// the site's assets (a PDF, an image), another origin (htmx would fetch it
// as text, or refuse it and leave a dead click), or a new tab or frame.
function leaveToBrowser(url, target) {
  let resolved;
  try {
    resolved = new URL(url, location.href);
  } catch {
    return false;
  }
  return (
    resolved.origin !== location.origin ||
    resolved.pathname.startsWith("/assets/") ||
    (target !== "" && target.toLowerCase() !== "_self")
  );
}

// Unboost such links and forms as htmx processes them, on load and in
// swapped content.
document.addEventListener("htmx:beforeProcessNode", (event) => {
  const elt = event.target;
  let exempt = false;
  if (elt instanceof HTMLAnchorElement) {
    const href = elt.getAttribute("href");
    exempt = href !== null && (elt.hasAttribute("download") || leaveToBrowser(href, elt.target));
  } else if (elt instanceof HTMLFormElement) {
    // Attributes, not properties: a field named `action` or `target`
    // shadows the form's property.
    const action = elt.getAttribute("action");
    exempt = leaveToBrowser(action ?? location.href, elt.getAttribute("target") ?? "");
  }
  if (exempt) elt.setAttribute("hx-boost", "false");
});

// A submit button can send its form elsewhere (`formaction`, `formtarget`),
// or close its <dialog> (`formmethod="dialog"`, which htmx would swallow).
// htmx listens on the form, so stopping the event on its way there leaves
// the submit to the browser. The site's own submit listeners on the form
// or document don't see these submits either.
document.addEventListener(
  "submit",
  (event) => {
    const button = event.submitter;
    if (!button) return;
    if (button.getAttribute("formmethod")?.toLowerCase() === "dialog") {
      event.stopPropagation();
      return;
    }
    const action = button.getAttribute("formaction");
    const target = button.getAttribute("formtarget");
    if (action === null && target === null) return;
    if (leaveToBrowser(action ?? location.href, target ?? "")) event.stopPropagation();
  },
  true,
);

// A boosted link whose response isn't a page (a route serving JSON or a
// file): let the browser load it instead of swapping its bytes in.
document.addEventListener("htmx:beforeSwap", (event) => {
  const { boosted, shouldSwap, xhr, requestConfig, pathInfo } = event.detail;
  if (!shouldSwap || !boosted || requestConfig.verb !== "get") return;
  const type = xhr.getResponseHeader("Content-Type") || "";
  if (type.startsWith("text/html")) return;
  event.detail.shouldSwap = false;
  location.href = xhr.responseURL + (pathInfo.anchor ? `#${pathInfo.anchor}` : "");
});

// After a whole-page swap (boosted, or the engine's 404 retargeted to the
// body), move focus to the new page's <main>, as a real page load would,
// so keyboard and screen-reader users start there. Unless htmx already
// focused something (an `autofocus` field, an input it kept).
document.addEventListener("htmx:afterSettle", (event) => {
  if (!event.detail.boosted && event.target !== document.body) return;
  if (document.activeElement && document.activeElement !== document.body) return;
  const main = document.querySelector("main");
  if (!main) return;
  main.setAttribute("tabindex", "-1");
  main.focus({ preventScroll: true });
});
