<div align="right">
  <b>English</b> | <a href="README.ru.md">Русский</a>
</div>

# rust-video-stream

[![PyPI version](https://img.shields.io/pypi/v/rust-video-stream.svg)](https://pypi.org/project/rust-video-stream/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)


**Ultra-low latency Screen, Window & Unity Camera WebRTC streamer (H.264 + Opus + DataChannel) for Python**, powered by Rust (`PyO3` + `tokio` + `webrtc-rs` + `openh264` + `xcap` + `memmap2`).

Designed as a zero-GIL drop-in engine for **FastAPI** / **Starlette** / **aiohttp** applications that need real-time streaming (60–144 FPS) with stereo audio and remote input control without blocking Python's `asyncio` event loop.

---

## Features

- **3 Capture Modes:**
  1. **Primary Monitor** (`xcap`) — full-screen capture across Windows, macOS, and Linux.
  2. **Specific Window** (`window_id`) — capture a chosen application window from the list of available windows (`GET /windows`), even if it is overlapped by other windows. Selection is by stable `id`, not by title, so identical or changing titles do not break the choice.
  3. **Direct Unity Camera via Shared Memory** (`use_shared_memory=True`) — zero-network-latency (< 1 ms) RGBA frame ingestion from a Unity `RenderTexture` via cached memory-mapped file (`unity_webrtc_shm.bin`), streaming cleanly without game UI.
- **Zero-Allocation Hot Loop** — reuses frame buffers, YUV planes, and memory-mapped file handles across frames to eliminate allocator jitter at 60–144 FPS.
- **Stereo Opus Audio Streaming** (`push_audio_opus`) — injects real-time 48 kHz Opus audio packets alongside the H.264 video track.
- **Bidirectional Control DataChannel** (`poll_control_messages`) — receives mouse, keyboard, or custom JSON commands from WebRTC clients into a lock-free queue (`crossbeam_queue`) for instant execution in Python or Unity.
- **Single-Encode Multi-Viewer Broadcast** (`openh264`) — encodes each frame once in `ScreenContentRealTime` mode and broadcasts to all connected peers with a minimal 2-frame buffer to prevent latency buildup.
- **Zero-Idle CPU Usage** — automatically pauses capture and encoding when no viewers are connected.

---

## Installation

```bash
pip install rust-video-stream
```

*(Pre-built `abi3` wheels support Python 3.10 – 3.14+ on Windows, macOS, and Linux without requiring a Rust compiler).*

---

## Quick Start with FastAPI

### 1. Backend (`main.py`)

```python
import asyncio
from contextlib import asynccontextmanager
from typing import Optional
from fastapi import FastAPI
from pydantic import BaseModel
from rust_video_stream import ScreenWebRTCServer

rtc_server: Optional[ScreenWebRTCServer] = None
control_task: Optional[asyncio.Task] = None

async def process_remote_controls():
    """Polls incoming DataChannel commands (mouse/keyboard/JSON) at ~120 Hz."""
    while rtc_server is not None:
        messages = rtc_server.poll_control_messages()
        for msg in messages:
            # Handle input command (e.g., forward to Unity or OS input controller)
            print(f"[Control Input] {msg}")
        await asyncio.sleep(0.008)

@asynccontextmanager
async def lifespan(app: FastAPI):
    global rtc_server, control_task
    # Mode 1: Full screen -> window_title=None, use_shared_memory=False
    # Mode 2: Specific window -> window_title="Unity", use_shared_memory=False
    # Mode 3: Unity Camera Shared Memory -> use_shared_memory=True
    rtc_server = ScreenWebRTCServer(
        fps=60,
        max_width=1920,
        quality=85,
        window_title=None,
        use_shared_memory=False,
    )
    control_task = asyncio.create_task(process_remote_controls())
    yield
    if control_task:
        control_task.cancel()
    if rtc_server is not None:
        rtc_server.shutdown()
        rtc_server = None

app = FastAPI(lifespan=lifespan)

class WebRTCOffer(BaseModel):
    sdp: str
    type: str
    fps: int = 60
    max_width: int = 1920
    quality: int = 85
    window_title: Optional[str] = None   # kept for backward compatibility
    window_id: Optional[int] = None      # window selection by id
    use_shared_memory: Optional[bool] = None

@app.get("/api/stream/windows")
async def list_windows():
    """List of visible windows: [{"id": int, "title": str}, ...]."""
    wins = await asyncio.to_thread(rtc_server.list_windows)
    return [{"id": wid, "title": title} for wid, title in wins]

@app.post("/api/stream/offer")
async def stream_offer(offer: WebRTCOffer):
    answer_sdp = await asyncio.to_thread(
        rtc_server.create_answer,
        offer.sdp,
        offer.type,
        offer.fps,
        offer.max_width,
        offer.quality,
        offer.window_title,
        offer.window_id,
        offer.use_shared_memory,
    )
    return {"sdp": answer_sdp, "type": "answer"}
```

### 2. Frontend (`index.html`) — Video, Audio & Remote Control

```html
<select id="screen_window" style="width: 220px;">
    <option value="">Full screen</option>
</select>
<button type="button" onclick="refreshWindows()">⟳</button>
<video id="stream" autoplay muted playsinline controls style="width: 100%; background: #000;"></video>

<script>
async function refreshWindows() {
    const sel = document.getElementById("screen_window");
    const prev = sel.value;
    try {
        const res = await fetch("/api/stream/windows");
        if (!res.ok) throw new Error(`windows: ${res.status}`);
        const wins = await res.json();
        sel.innerHTML = '<option value="">Full screen</option>';
        for (const w of wins) {
            const opt = document.createElement("option");
            opt.value = String(w.id);
            opt.textContent = w.title;
            sel.appendChild(opt);
        }
        const still = [...sel.options].find(o => o.value === prev);
        sel.value = still ? prev : "";
    } catch (e) {
        console.error("refreshWindows:", e);
    }
}

async function startStream() {
    const video = document.getElementById("stream");
    const pc = new RTCPeerConnection({
        iceServers: [{ urls: "stun:stun.l.google.com:19302" }]
    });

    const controlChannel = pc.createDataChannel("control", { ordered: false, maxRetransmits: 0 });
    controlChannel.onopen = () => {
        video.addEventListener("mousedown", (e) => {
            const rect = video.getBoundingClientRect();
            const payload = JSON.stringify({
                type: "mousedown",
                x: (e.clientX - rect.left) / rect.width,
                y: (e.clientY - rect.top) / rect.height,
                button: e.button
            });
            if (controlChannel.readyState === "open") {
                controlChannel.send(payload);
            }
        });
    };

    const remoteStream = new MediaStream();
    video.srcObject = remoteStream;
    pc.ontrack = (event) => {
        remoteStream.addTrack(event.track);
        video.muted = true;
        video.play().catch(() => {});
    };

    pc.addTransceiver("video", { direction: "recvonly" });
    pc.addTransceiver("audio", { direction: "recvonly" });

    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);

    const windowVal = (document.getElementById("screen_window")?.value || "").trim();
    const windowId = windowVal ? parseInt(windowVal, 10) : null;

    const res = await fetch("/api/stream/offer", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
            sdp: pc.localDescription.sdp,
            type: pc.localDescription.type,
            fps: 60,
            max_width: 1920,
            quality: 85,
            window_id: Number.isFinite(windowId) ? windowId : null,
            use_shared_memory: false
        })
    });

    if (!res.ok) {
        throw new Error(`offer failed: ${res.status} ${await res.text()}`);
    }
    const answer = await res.json();
    await pc.setRemoteDescription(new RTCSessionDescription(answer));
}

refreshWindows();
startStream().catch((e) => console.error("stream error:", e));
</script>
```

---

## Unity Shared Memory Protocol (`use_shared_memory=True`)

When `use_shared_memory=True` is enabled, the server caches a memory-mapped view of `<OS Temp Dir>/unity_webrtc_shm.bin` and reads raw `RGBA32` frames using the following binary layout (Little-Endian):

| Offset | Size | Type | Description |
| :--- | :--- | :--- | :--- |
| `0` | 8 bytes | `uint64` | `frame_id` — incremented atomically by Unity after writing pixel data |
| `8` | 4 bytes | `uint32` | `width` — frame width in pixels |
| `12` | 4 bytes | `uint32` | `height` — frame height in pixels |
| `16` | `width * height * 4` | `uint8[]` | Raw `RGBA32` pixel buffer |

The server re-opens the file once per second and remaps it if the size/inode changed, so a recreated shm file (e.g. after a resolution change) is picked up automatically.

---

## API Reference

### `ScreenWebRTCServer(fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=False)`
Creates the background capture & H.264 encoding engine.
- **`fps`** (`int`): Target capture and stream frame rate (`1` – `144`).
- **`max_width`** (`int`): Maximum frame width in pixels (`320` – `3840`). Aspect ratio is preserved automatically.
- **`quality`** (`int`): Target bitrate scaling factor (`10` – `100`, maps to `1.5 Mbps` – `10 Mbps`).
- **`window_title`** (`Optional[str]`): Case-insensitive substring of the window title to capture when `use_shared_memory=False`.
- **`use_shared_memory`** (`bool`): Read raw `RGBA32` frames from `unity_webrtc_shm.bin` instead of capturing OS screen/windows.

### `create_answer(sdp, sdp_type, fps=60, max_width=1920, quality=80, window_title=None, window_id=None, use_shared_memory=None) -> str`
Processes a client WebRTC SDP offer, updates stream parameters on the fly, sets up Video (H.264), Audio (Opus), and DataChannel handlers, and returns the SDP answer string. *(Blocking call — wrap in `asyncio.to_thread` inside async routes).*

### `push_audio_opus(opus_packet: bytes) -> None`
Broadcasts an encoded 20 ms Opus audio frame (48 kHz, stereo) to all connected WebRTC peers. Zero-overhead no-op when no viewers are connected.

### `poll_control_messages() -> list[str]`
Drains and returns all incoming UTF-8 messages received via client WebRTC DataChannels without blocking.

### `shutdown() -> None`
Stops the background capture loop and releases system resources.

### `list_windows() -> list[tuple[int, str]]`
Returns visible non-minimized windows as `(id, title)` pairs. Use the `id` in `create_answer(..., window_id=...)`.

---

## License

MIT License