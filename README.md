# rust-video-stream

[![PyPI version](https://img.shields.io/pypi/v/rust-video-stream.svg)](https://pypi.org/project/rust-video-stream/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)


**Cross-platform High-FPS Screen & Window WebRTC H.264 streamer for Python**, powered by Rust (`PyO3` + `tokio` + `webrtc-rs` + `openh264` + `xcap`).

Designed as a zero-GIL drop-in engine for **FastAPI** / **Starlette** / **aiohttp** applications that need ultra-low latency screen or specific application window streaming (e.g., Unity games, editors, dashboards) at 60–144 FPS without blocking Python's `asyncio` event loop.

---

## Features

- **Full Screen or Specific Window Capture** (`xcap`) — stream the primary monitor or target a specific application window by title (e.g., `"Unity"` or `"Colosseum"`).
- **Cross-Platform** — supports **Windows**, **macOS**, and **Linux** (X11 / PipeWire).
- **SIMD Image Scaling & Color Conversion** (`fast_image_resize` + `yuv`) — fast RGBA resizing and YUV420p conversion completely outside the Python GIL.
- **Single-Encode Multi-Viewer Broadcast** (`openh264`) — encodes each frame to H.264 once and broadcasts it to all connected WebRTC peers via `tokio::sync::broadcast`.
- **Zero-Idle CPU Usage** — automatically pauses capture and encoding when no viewers are connected.
- **Dynamic Runtime Tuning** — adjust target FPS, max resolution width, bitrate (`quality`), and target `window_title` on the fly.

---

## Installation

```bash
pip install rust-video-stream
```

*(Pre-built `abi3` wheels support Python 3.10 – 3.14+ without requiring a Rust compiler).*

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
    # Pass window_title="Unity" to capture only the Unity window,
    # or window_title=None to capture the entire primary screen.
    rtc_server = ScreenWebRTCServer(
        fps=60,
        max_width=1920,
        quality=85,
        window_title=None,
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

@app.post("/api/screen/offer")
async def screen_offer(offer: WebRTCOffer):
    answer_sdp = await asyncio.to_thread(
        rtc_server.create_answer,
        offer.sdp,
        offer.type,
        offer.fps,
        offer.max_width,
        offer.quality,
        offer.window_title,
    )
    return {"sdp": answer_sdp, "type": "answer"}
```

### 2. Frontend (`index.html`)

```html
<video id="screen" autoplay playsinline muted style="width: 100%; background: #000;"></video>

<script>
async function startStream() {
    const video = document.getElementById("screen");
    const pc = new RTCPeerConnection({
        iceServers: [{ urls: "stun:https://google.com" }]
    });

    pc.ontrack = (event) => {
        const stream = (event.streams && event.streams)
            ? event.streams
            : new MediaStream([event.track]);
        video.srcObject = stream;
        video.play().catch(() => {});
    };

    const offer = await pc.createOffer({
        offerToReceiveVideo: true,
        offerToReceiveAudio: false
    });
    await pc.setLocalDescription(offer);

    const res = await fetch("/api/screen/offer", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
            sdp: pc.localDescription.sdp,
            type: pc.localDescription.type,
            fps: 60,
            max_width: 1920,
            quality: 85,
            window_title: "Unity" // optional: stream only matching window
        })
    });

    const answer = await res.json();
    await pc.setRemoteDescription(new RTCSessionDescription(answer));
}

startStream();
</script>
```

---

## API Reference

### `ScreenWebRTCServer(fps=60, max_width=1920, quality=80, window_title=None)`
Creates the background capture & H.264 encoding engine.
- **`fps`** (`int`): Target capture and stream frame rate (`1` – `144`).
- **`max_width`** (`int`): Maximum frame width in pixels (`320` – `3840`). Aspect ratio is preserved automatically.
- **`quality`** (`int`): Target bitrate scaling factor (`10` – `100`, maps to `1.5 Mbps` – `10 Mbps`).
- **`window_title`** (`Optional[str]`): Case-insensitive substring of the window title to capture. If `None`, captures the primary monitor.

### `create_answer(sdp, sdp_type, fps=60, max_width=1920, quality=80, window_title=None) -> str`
Processes a client WebRTC SDP offer, updates stream parameters on the fly, and returns the SDP answer string. *(Blocking call — wrap in `asyncio.to_thread` inside async routes).*

### `shutdown() -> None`
Stops the background capture loop and releases system resources.

---

## License

MIT License
