class ScreenWebRTCServer:
    def __init__(self, fps: int = 60, max_width: int = 1920, quality: int = 80, window_title: str | None = None) -> None: ...
    def create_answer(
        self,
        sdp: str,
        sdp_type: str,
        fps: int = 60,
        max_width: int = 1920,
        quality: int = 80,
        window_title: str | None = None
    ) -> str: ...
    def shutdown(self) -> None: ...
