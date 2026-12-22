<div align="right">
  <a href="README.md">English</a> | <b>Русский</b>
</div>

# rust-video-stream

[![PyPI version](https://img.shields.io/pypi/v/rust-video-stream.svg)](https://pypi.org/project/rust-video-stream/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

**Сверхнизколатентный WebRTC-стример экрана, окон и камеры Unity (H.264 + Opus + DataChannel) для Python**, написанный на Rust (`PyO3` + `tokio` + `webrtc-rs` + `openh264` + `xcap` + `memmap2`).

Спроектирован как готовый движок без захвата GIL для приложений на **FastAPI** / **Starlette** / **aiohttp**, которым требуется трансляция в реальном времени (60–144 FPS) со стереозвуком и удаленным управлением вводом без блокировки цикла событий `asyncio` в Python.

---

## Возможности

- **3 режима захвата:**
  1. **Основной монитор** (`xcap`) — полноэкранный захват в Windows, macOS и Linux.
  2. **Конкретное окно** (`window_id`) — захват выбранного окна приложения из списка доступных окон (`GET /windows`), даже если оно перекрыто другими окнами. Выбор идёт по стабильному `id`, а не по заголовку, поэтому одинаковые или меняющиеся заголовки не ломают выбор.
  3. **Прямой захват камеры Unity через разделяемую память** (`use_shared_memory=True`) — передача сырых RGBA-кадров из Unity `RenderTexture` с нулевой сетевой задержкой (< 1 мс) через кэшированный файл в памяти (`unity_webrtc_shm.bin`), без интерфейса игры.
- **Горячий цикл без аллокаций (Zero-Allocation)** — переиспользует буферы кадров, YUV-плоскости и дескрипторы отображаемых в память файлов между кадрами, устраняя микрофризы сборщика/аллокатора на 60–144 FPS.
- **Стриминг стереозвука Opus** (`push_audio_opus`) — передача аудиопакетов Opus (48 кГц) в реальном времени параллельно с видеопотоком H.264.
- **Двусторонний DataChannel для управления** (`poll_control_messages`) — принимает события мыши, клавиатуры или произвольные JSON-команды от WebRTC-клиентов в lock-free очередь (`crossbeam_queue`) для мгновенной обработки в Python или Unity.
- **Единое кодирование для множества зрителей** (`openh264`) — кодирует каждый кадр один раз в режиме `ScreenContentRealTime` и рассылает всем подключенным пирам с минимальным буфером в 2 кадра для предотвращения накопления задержки.
- **Нулевая нагрузка на CPU в простое** — автоматически приостанавливает захват и кодирование, когда нет активных зрителей.

---

## Установка

```bash
pip install rust-video-stream
```

*(Готовые `abi3`-сборки поддерживают Python 3.10 – 3.14+ на Windows, macOS и Linux и не требуют установленного компилятора Rust).*

---

## Быстрый старт с FastAPI

### 1. Бэкенд (`main.py`)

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
    """Опрашивает входящие команды из DataChannel (мышь/клавиатура/JSON) с частотой ~120 Гц."""
    while rtc_server is not None:
        messages = rtc_server.poll_control_messages()
        for msg in messages:
            # Обработка команды ввода (например, передача в Unity или контроллер ввода ОС)
            print(f"[Control Input] {msg}")
        await asyncio.sleep(0.008)

@asynccontextmanager
async def lifespan(app: FastAPI):
    global rtc_server, control_task
    # Режим 1: Весь экран -> window_title=None, use_shared_memory=False
    # Режим 2: Конкретное окно -> window_title="Unity", use_shared_memory=False
    # Режим 3: Камера Unity (Shared Memory) -> use_shared_memory=True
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
    window_title: Optional[str] = None   # оставлено для совместимости
    window_id: Optional[int] = None      # выбор окна по id
    use_shared_memory: Optional[bool] = None

@app.get("/api/stream/windows")
async def list_windows():
    """Список видимых окон: [{"id": int, "title": str}, ...]."""
    wins = await asyncio.to_thread(rtc_server.list_windows)
    return [{"id": wid, "title": title} for wid, title in wins]class WebRTCOffer(BaseModel):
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
        offer.window_id,
        offer.use_shared_memory,
    )
    return {"sdp": answer_sdp, "type": "answer"}
```

### 2. Фронтенд (`index.html`) — Видео, звук и удаленное управление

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

## Протокол Unity Shared Memory (`use_shared_memory=True`)

Когда включен режим `use_shared_memory=True`, сервер кэширует отображение в память файла `<Временная директория ОС>/unity_webrtc_shm.bin` и считывает сырые кадры `RGBA32` согласно следующей бинарной разметке (Little-Endian):

| Смещение | Размер | Тип | Описание |
| :--- | :--- | :--- | :--- |
| `0` | 8 байт | `uint64` | `frame_id` — атомарно увеличивается стороной Unity после записи пикселей |
| `8` | 4 байта | `uint32` | `width` — ширина кадра в пикселях |
| `12` | 4 байта | `uint32` | `height` — высота кадра в пикселях |
| `16` | `width * height * 4` | `uint8[]` | Сырой буфер пикселей `RGBA32` |

Сервер раз в секунду переоткрывает файл и пересоздаёт отображение, если размер/inode изменились, поэтому пересозданный shm-файл (например, после смены разрешения) подхватывается автоматически.

---

## Справочник API

### `ScreenWebRTCServer(fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=False)`
Создает фоновый движок захвата и H.264-кодирования.
- **`fps`** (`int`): Целевая частота кадров захвата и трансляции (`1` – `144`).
- **`max_width`** (`int`): Максимальная ширина кадра в пикселях (`320` – `3840`). Соотношение сторон сохраняется автоматически.
- **`quality`** (`int`): Коэффициент масштабирования целевого битрейта (`10` – `100`, соответствует диапазону `1.5 Мбит/с` – `10 Мбит/с`).
- **`window_title`** (`Optional[str]`): Регистронезависимая подстрока заголовка окна для захвата при `use_shared_memory=False`.
- **`use_shared_memory`** (`bool`): Читать сырые кадры `RGBA32` из `unity_webrtc_shm.bin` вместо захвата экрана или окон ОС.

### `create_answer(sdp, sdp_type, fps=60, max_width=1920, quality=80, window_title=None, window_id=None, use_shared_memory=None) -> str`
Обрабатывает клиентский WebRTC SDP offer, на лету обновляет параметры потока, настраивает обработчики видео (H.264), аудио (Opus) и DataChannel, после чего возвращает строку SDP answer. *(Блокирующий вызов — внутри асинхронных маршрутов оборачивайте в `asyncio.to_thread`).*

### `push_audio_opus(opus_packet: bytes) -> None`
Отправляет закодированный 20-миллисекундный аудиофрейм Opus (48 кГц, стерео) всем подключенным WebRTC-клиентам. При отсутствии зрителей выполняется мгновенно без накладных расходов.

### `poll_control_messages() -> list[str]`
Извлекает и возвращает все входящие UTF-8 сообщения, полученные через клиентские WebRTC DataChannel, без блокировки потока.

### `shutdown() -> None`
Останавливает фоновый цикл захвата и освобождает системные ресурсы.

### `list_windows() -> list[tuple[int, str]]`
Возвращает видимые несвёрнутые окна в виде пар `(id, title)`. Используйте `id` в `create_answer(..., window_id=...)`.

---

## Лицензия

MIT License
