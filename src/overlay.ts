import { getCurrentWindow } from "@tauri-apps/api/window";

function updateLabel() {
  const w = window.innerWidth;
  const h = window.innerHeight;
  const dpr = window.devicePixelRatio; // equals the display's Tauri scale_factor
  const label = document.getElementById("label")!;
  label.textContent = `${w}×${h} pt · ${Math.round(w * dpr)}×${Math.round(h * dpr)} px @${dpr}x`;
}

window.addEventListener("resize", updateLabel);
updateLabel();
getCurrentWindow().setIgnoreCursorEvents(true);
