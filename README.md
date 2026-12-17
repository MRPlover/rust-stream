# rust-video-stream

[![PyPI version](https://img.shields.io/pypi/v/rust-video-stream.svg)](https://pypi.org/project/rust-video-stream/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)


**Cross-platform High-FPS Screen, Window & Unity Camera WebRTC H.264 streamer for Python**, powered by Rust (`PyO3` + `tokio` + `webrtc-rs` + `openh264` + `xcap` + `memmap2`).

Designed as a zero-GIL drop-in engine for **FastAPI** / **Starlette** / **aiohttp** applications that need ultra-low latency streaming (60–144 FPS) from a monitor, a specific application window, or directly from a **Unity Camera** via Shared Memory without blocking Python's `asyncio` event loop.

---

## Features

- **3 Capture Modes:**
  1. **Primary Monitor** (`xcap`) — full-screen capture across Windows, macOS, and Linux.
  2. **Specific Window** (`window_title`) — capture only a matching application window (even if overlapped by other windows).
  3. **Direct Unity Camera via Shared Memory** (`use_shared_memory=True`) — zero-network-latency (< 1 ms) RGBA frame ingestion from a Unity `RenderTexture` via memory-mapped file (`unity_webrtc_shm.bin`), streaming cleanly without game UI.
- **SIMD Image Scaling & Color Conversion** (`fast_image_resize` + `yuv`) — fast RGBA resizing and YUV420p conversion completely outside the Python GIL.
- **Single-Encode Multi-Viewer Broadcast** (`openh264`) — encodes each frame to H.264 once and broadcasts it to all connected WebRTC peers via `tokio::sync::broadcast`.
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

@asynccontextmanager
async def lifespan(app: FastAPI):
    global rtc_server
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
    yield
    if rtc_server is not None:
        rtc_server.shutdown()

app = FastAPI(lifespan=lifespan)

class WebRTCOffer(BaseModel):
    sdp: str
    type: str
    fps: int = 60
    max_width: int = 1920
    quality: int = 85
    window_title: Optional[str] = None
    use_shared_memory: Optional[bool] = None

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
        offer.use_shared_memory,
    )
    return {"sdp": answer_sdp, "type": "answer"}
```

### 2. Frontend (`index.html`)

```html
<video id="stream" autoplay playsinline muted style="width: 100%; background: #000;"></video>

<script>
async function startStream() {
    const video = document.getElementById("stream");
    const pc = new RTCPeerConnection({
        iceServers: [{ urls: "stun:https://google.com" }]
    });

    pc.ontrack = (event) => {
        const stream = (event.streams && event.streams[0])
            ? event.streams[0]
            : new MediaStream([event.track]);
        video.srcObject = stream;
        video.play().catch(() => {});
    };

    pc.addTransceiver("video", { direction: "recvonly" });
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);

    const res = await fetch("/api/stream/offer", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
            sdp: pc.localDescription.sdp,
            type: pc.localDescription.type,
            fps: 60,
            max_width: 1920,
            quality: 85,
            use_shared_memory: true
        })
    });

    const answer = await res.json();
    await pc.setRemoteDescription(new RTCSessionDescription(answer));
}

startStream();
</script>
```

---

## Unity Shared Memory Protocol (`use_shared_memory=True`)

When `use_shared_memory=True` is enabled, the server reads raw `RGBA32` frames from `<OS Temp Dir>/unity_webrtc_shm.bin` using the following binary layout (Little-Endian):

| Offset | Size | Type | Description |
| :--- | :--- | :--- | :--- |
| `0` | 8 bytes | `uint64` | `frame_id` — incremented atomically by Unity after writing pixel data |
| `8` | 4 bytes | `uint32` | `width` — frame width in pixels |
| `12` | 4 bytes | `uint32` | `height` — frame height in pixels |
| `16` | `width * height * 4` | `uint8[]` | Raw `RGBA32` pixel buffer |

---

## API Reference

### `ScreenWebRTCServer(fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=False)`
Creates the background capture & H.264 encoding engine.
- **`fps`** (`int`): Target capture and stream frame rate (`1` – `144`).
- **`max_width`** (`int`): Maximum frame width in pixels (`320` – `3840`). Aspect ratio is preserved automatically.
- **`quality`** (`int`): Target bitrate scaling factor (`10` – `100`, maps to `1.5 Mbps` – `10 Mbps`).
- **`window_title`** (`Optional[str]`): Case-insensitive substring of the window title to capture when `use_shared_memory=False`.
- **`use_shared_memory`** (`bool`): Read raw `RGBA32` frames from `unity_webrtc_shm.bin` instead of capturing OS screen/windows.

### `create_answer(sdp, sdp_type, fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=None) -> str`
Processes a client WebRTC SDP offer, updates stream parameters on the fly, and returns the SDP answer string. *(Blocking call — wrap in `asyncio.to_thread` inside async routes).*

### `shutdown() -> None`
Stops the background capture loop and releases system resources.

---

## License

MIT License
