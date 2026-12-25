// Move the run token from the printed link into this tab's storage, so it does
// not stay in the address bar and a reload keeps working. The sketch page does
// the same in src/fastled/frontend/src/ui/terminalToken.ts.
(() => {
  try {
    const fields = new URLSearchParams(location.hash.slice(1));
    const token = fields.get('fastled-terminal');
    if (!token) return;
    sessionStorage.setItem('fastled.terminal.run', token);
    fields.delete('fastled-terminal');
    const rest = fields.toString();
    history.replaceState(null, '', location.pathname + location.search + (rest ? '#' + rest : ''));
  } catch (_) {}
})();
