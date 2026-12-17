# rust-video-stream

[![PyPI version](https://img.shields.io/pypi/v/rust-video-stream.svg)](https://pypi.org/project/rust-video-stream/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

**High-FPS Windows DXGI screen capture and WebRTC H.264 streamer for Python**, powered by Rust (`PyO3` + `tokio` + `webrtc-rs` + `openh264`).

Designed as a zero-GIL drop-in engine for **FastAPI** / **Starlette** / **aiohttp** applications that need ultra-low latency screen streaming (60–144 FPS) without blocking Python's `asyncio` event loop.

---

## Features

- **Hardware-level DXGI Desktop Duplication** (`scrap`) — captures frames directly from Windows GPU memory in ~1–2 ms.
- **SIMD Image Scaling & Color Conversion** (`fast_image_resize` + `yuv`) — fast BGRA resizing and YUV420p conversion completely outside the Python GIL.
- **Single-Encode Multi-Viewer Broadcast** (`openh264`) — encodes each frame to H.264 once and broadcasts it to all connected WebRTC peers via `tokio::sync::broadcast`.
- **Zero-Idle CPU Usage** — automatically pauses capture and encoding when no viewers are connected.
- **Dynamic Runtime Tuning** — adjust target FPS, max resolution width, and bitrate (`quality`) on the fly per connection.

---

## Installation

```bash
pip install rust-video-stream
```

> **Note:** Pre-built wheels (`abi3`) are compiled for **Windows 10/11 (x64)** and support **Python 3.10 – 3.14+** without requiring a Rust compiler.

---

## Quick Start with FastAPI

### 1. Backend (`main.py`)

```python
import asyncio
from contextlib import asynccontextmanager
from fastapi import FastAPI
from pydantic import BaseModel
from rust_video_stream import ScreenWebRTCServer

rtc_server: ScreenWebRTCServer | None = None


@asynccontextmanager
async def lifespan(app: FastAPI):
    global rtc_server
    rtc_server = ScreenWebRTCServer(fps=60, max_width=1920, quality=80)
    yield
    if rtc_server is not None:
        rtc_server.shutdown()


app = FastAPI(lifespan=lifespan)


class WebRTCOffer(BaseModel):
    sdp: str
    type: str
    fps: int = 60
    max_width: int = 1920
    quality: int = 80


@app.post("/api/screen/offer")
async def screen_offer(offer: WebRTCOffer):
    answer_sdp = await asyncio.to_thread(
        rtc_server.create_answer,
        offer.sdp,
        offer.type,
        offer.fps,
        offer.max_width,
        offer.quality,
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
        const stream = (event.streams && event.streams[0])
            ? event.streams[0]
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
            quality: 80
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

### `ScreenWebRTCServer(fps: int = 60, max_width: int = 1920, quality: int = 80)`
Creates the background capture & H.264 encoding engine.
- **`fps`**: Target capture and stream frame rate (`1` – `144`).
- **`max_width`**: Maximum frame width in pixels (`320` – `3840`). Aspect ratio is preserved automatically.
- **`quality`**: Target bitrate scaling factor (`10` – `100`, maps to `1.5 Mbps` – `10 Mbps`).

### `create_answer(sdp: str, sdp_type: str, fps: int = 60, max_width: int = 1920, quality: int = 80) -> str`
Processes a client WebRTC SDP offer, updates stream parameters, and returns the SDP answer string. *(Blocking call — wrap in `asyncio.to_thread` inside async routes).*

### `shutdown() -> None`
Stops the background DXGI capture loop and releases system resources.

---

## License

MIT License
