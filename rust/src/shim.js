// Stands in for pywebview, so ui/index.html runs unchanged (the Android app does the same in android/web/android.js).
// Every pywebview.api.x(...) the page calls becomes invoke('api', {name: 'x', args: [...]}), answered in window.rs.
(() => {
  const names = ['state', 'track', 'levels', 'next_look', 'set_lock', 'set_mood', 'set_color', 'set_style', 'fullscreen',
                 'toggle_screen', 'toggle_dual', 'swap', 'seek', 'play_pause', 'next_track', 'prev_track', 'volume'];
  const api = {};
  for (const name of names) api[name] = (...args) => window.__TAURI__.core.invoke('api', { name, args });
  window.pywebview = { api };
  addEventListener('DOMContentLoaded', () => dispatchEvent(new Event('pywebviewready')));
})();
