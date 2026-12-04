// The right column leaves the grid for a drawer over #main whenever
// #main would be under 560px beside it (base.css's `.main-narrow`).
// Watching #main alone looped: taking the column out widens #main past
// 560, which put the column back, every frame (a window about 800px wide
// with the sidebar open). So the column's width is remembered when it
// leaves, and it comes back only once #main has room for it; the reaction
// waits a frame and skips a no-change.
const ROOM = 560;

//
// A column already open when the window (or the
// sidebar) leaves #main under 560px collapses instead, so nothing covers the
// transcript; only a column the person opens while #main has no room for it
// is the drawer, their own choice to cover its right edge.
export function watchMainNarrow(main, shell, rightcol, collapse = () => {}) {
  if (typeof ResizeObserver === "undefined" || !main) return;
  let hiddenWidth = 0; // the column's width when it left the grid, 0 if closed
  let frame = 0;
  // A column open by the first layout (a remembered preference at boot) is
  // no fresh choice either, so it collapses too.
  let wasOpen = null;
  const update = () => {
    frame = 0;
    const open = shell.classList.contains("rightcol-open");
    const justOpened = wasOpen !== null && open && !wasOpen;
    wasOpen = open;
    const narrow = shell.classList.contains("main-narrow");
    const width = main.clientWidth;
    const next = narrow ? width - hiddenWidth < ROOM : width < ROOM;
    if (next === narrow) return;
    if (next && open && !justOpened) {
      collapse();
      wasOpen = false;
      return;
    }
    if (next) hiddenWidth = rightcol.getBoundingClientRect().width;
    shell.classList.toggle("main-narrow", next);
  };
  new ResizeObserver(() => {
    if (!frame) frame = requestAnimationFrame(update);
  }).observe(main);
}
