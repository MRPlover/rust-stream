from typing import Optional

class ScreenWebRTCServer:
    def __init__(
        self,
        fps: int = 60,
        max_width: int = 1920,
        quality: int = 80,
        window_title: Optional[str] = None,
        use_shared_memory: bool = False,
    ) -> None: ...

    def create_answer(
        self,
        sdp: str,
        sdp_type: str,
        fps: int = 60,
        max_width: int = 1920,
        quality: int = 80,
        window_title: Optional[str] = None,
        use_shared_memory: Optional[bool] = None,
    ) -> str: ...

    def shutdown(self) -> None: ...
