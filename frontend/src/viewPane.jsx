import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';

// Kept-alive views (seamless navigation pass).
//
// Every page/view renders inside a ViewPane that stays mounted once opened.
// Switching tabs only flips which pane is visible — no unmount, no remount, no
// refetch-before-paint — so the destination appears in the next frame with its
// state and scroll position intact. Inactive panes are `visibility: hidden`
// (layout kept current, so showing one is a repaint, not a relayout) and
// `inert` (no focus, no pointer, out of the accessibility tree).
//
// Switching must not re-render the views themselves (the Grid alone is ~2,000
// cells), so the pane's live `active` flag is exposed only as a ref; views
// re-render only for `refreshToken`, which changes after the switch has been
// painted. What views use:
//   usePaneActiveRef() — global key handlers / timers bail out while hidden
//   useRefreshToken()  — increments each time the pane is shown again; data
//                        loads rerun on it in the background, without
//                        clearing what is already on screen
//   useOnReactivate()  — callback form of the same
//   useViewReady()     — a view that loads data reports when its first load
//                        settled; until then App keeps the previous view up

const PaneContext = createContext({ activeRef: { current: true }, reportReady: () => {} });
const RefreshContext = createContext(0);

export function ViewPane({ viewKey, active, selfReady = false, onReady, children }) {
  const activeRef = useRef(active);
  activeRef.current = active;
  const paneRef = useRef(null);

  const [refreshToken, setRefreshToken] = useState(0);
  const wasActiveRef = useRef(active);
  useEffect(() => {
    if (active && !wasActiveRef.current) setRefreshToken((t) => t + 1);
    wasActiveRef.current = active;
  }, [active]);

  // Leaving: don't strand keyboard focus inside a hidden pane.
  useLayoutEffect(() => {
    if (!active && paneRef.current?.contains(document.activeElement)) {
      document.activeElement.blur();
    }
  }, [active]);

  const reportReady = useCallback(() => onReady(viewKey), [onReady, viewKey]);
  useEffect(() => {
    if (!selfReady) reportReady();
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const pane = useMemo(() => ({ activeRef, reportReady }), [reportReady]);

  return (
    <div
      ref={paneRef}
      className={`view-pane${active ? ' is-active' : ''}`}
      data-view={viewKey}
      {...(active ? {} : { inert: '', 'aria-hidden': 'true' })}
    >
      <PaneContext.Provider value={pane}>
        <RefreshContext.Provider value={refreshToken}>{children}</RefreshContext.Provider>
      </PaneContext.Provider>
    </div>
  );
}

export function usePaneActiveRef() {
  return useContext(PaneContext).activeRef;
}

export function useRefreshToken() {
  return useContext(RefreshContext);
}

// Report the view's first load as settled (ready = true once data or an error
// is on screen). Later reloads don't matter: the pane is already shown.
export function useViewReady(ready) {
  const { reportReady } = useContext(PaneContext);
  useEffect(() => {
    if (ready) reportReady();
  }, [ready, reportReady]);
}

// Run `callback` each time the pane is shown again (not on first mount).
export function useOnReactivate(callback) {
  const refreshToken = useContext(RefreshContext);
  const callbackRef = useRef(callback);
  callbackRef.current = callback;
  useEffect(() => {
    if (refreshToken > 0) callbackRef.current();
  }, [refreshToken]);
}
