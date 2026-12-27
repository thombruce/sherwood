// Sherwood's additions to htmx (`Site::htmx`).

// Boost only what htmx can swap in. A download, one of the site's assets (a
// PDF, an image) or another origin's link or form would be fetched as text,
// or refused (htmx only requests its own origin), leaving a dead click; a
// browser handles them as it would without htmx.
document.addEventListener("htmx:beforeProcessNode", (event) => {
  const elt = event.target;
  const url = elt instanceof HTMLAnchorElement ? elt.getAttribute("href")
    : elt instanceof HTMLFormElement ? elt.getAttribute("action")
    : null;
  if (url === null) return;
  let target;
  try {
    target = new URL(url, location.href);
  } catch {
    return;
  }
  if (
    elt.hasAttribute("download") ||
    target.origin !== location.origin ||
    target.pathname.startsWith("/assets/")
  ) {
    elt.setAttribute("hx-boost", "false");
  }
});

// A boosted link whose response isn't a page (a route serving JSON or a
// file): let the browser load it instead of swapping its bytes in.
document.addEventListener("htmx:beforeSwap", (event) => {
  const { boosted, xhr, requestConfig } = event.detail;
  if (!boosted || requestConfig.verb !== "get") return;
  const type = xhr.getResponseHeader("Content-Type") || "";
  if (type.startsWith("text/html")) return;
  event.detail.shouldSwap = false;
  location.href = xhr.responseURL;
});

// After a boosted swap, move focus to the new page's <main>, as a real page
// load would, so keyboard and screen-reader users start there. Unless htmx
// already focused something (an `autofocus` field, an input it kept).
document.addEventListener("htmx:afterSettle", (event) => {
  if (!event.detail.boosted) return;
  if (document.activeElement && document.activeElement !== document.body) return;
  const main = document.querySelector("main");
  if (!main) return;
  main.setAttribute("tabindex", "-1");
  main.focus({ preventScroll: true });
});
