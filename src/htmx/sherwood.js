// Sherwood: after a boosted swap, move focus to the new page's <main>, as a
// real page load would, so keyboard and screen-reader users start there.
document.addEventListener("htmx:afterSettle", (event) => {
  if (!event.detail.boosted) return;
  const main = document.querySelector("main");
  if (!main) return;
  main.setAttribute("tabindex", "-1");
  main.focus({ preventScroll: true });
});
