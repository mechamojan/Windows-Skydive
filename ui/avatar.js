const invoke = window.__TAURI__.core.invoke;
let down = null, dragging = false;
const el = document.getElementById('muse');
el.addEventListener('mousedown', (e) => { down = [e.screenX, e.screenY]; dragging = false; });
window.addEventListener('mousemove', (e) => {
  if (!down || dragging) return;
  if (Math.abs(e.screenX - down[0]) + Math.abs(e.screenY - down[1]) > 6) {
    dragging = true;
    invoke('start_avatar_drag');
  }
});
window.addEventListener('mouseup', () => {
  if (down && !dragging) invoke('toggle_chat');
  down = null; dragging = false;
});
