import { listen } from "@tauri-apps/api/event";

interface MirrorFrame {
  data: string;
  width: number;
  height: number;
}

const img = document.getElementById("frame") as HTMLImageElement;

listen<MirrorFrame>("mirror-frame", ({ payload }) => {
  img.src = `data:image/jpeg;base64,${payload.data}`;
});
