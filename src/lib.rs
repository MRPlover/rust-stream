use bytes::Bytes;
use crossbeam_queue::SegQueue;
use fast_image_resize as fr;
use memmap2::{Mmap, MmapOptions};
use openh264::encoder::{Encoder, EncoderConfig, RateControlMode, UsageType};
use openh264::formats::YUVSlices;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::sync::broadcast;

use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

use xcap::{Monitor, Window};
use yuv::{rgba_to_yuv420, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};

struct StreamConfig {
    fps: AtomicU32,
    max_width: AtomicU32,
    bitrate_bps: AtomicU32,
    running: AtomicBool,
    force_keyframe: AtomicBool,
    window_title: RwLock<Option<String>>,
    use_shared_memory: AtomicBool,
}

/// Кэшированный доступ к Shared Memory без постоянных open/mmap
struct ShmReader {
    path: PathBuf,
    file: Option<File>,
    mmap: Option<Mmap>,
    mapped_len: usize,
    last_frame_id: u64,
    scratch_buf: Vec<u8>,
    // FIX (D): периодически переоткрываем файл, чтобы подхватить новый inode
    last_reopen: Instant,
}

impl ShmReader {
    fn new() -> Self {
        Self {
            path: std::env::temp_dir().join("unity_webrtc_shm.bin"),
            file: None,
            mmap: None,
            mapped_len: 0,
            last_frame_id: 0,
            scratch_buf: Vec::new(),
            last_reopen: Instant::now() - Duration::from_secs(10),
        }
    }

    fn read_frame(&mut self) -> Option<(u32, u32, &[u8])> {
        // FIX (D): раз в секунду переоткрываем файл — если Unity пересоздал shm,
        // старый mmap указывал бы на старый inode и «залипал».
        if self.last_reopen.elapsed() > Duration::from_secs(1) {
            self.last_reopen = Instant::now();
            let reopened = OpenOptions::new().read(true).open(&self.path).ok();
            match (reopened, self.file.as_ref()) {
                (Some(new_file), Some(old_file)) => {
                    let new_len = new_file.metadata().ok().map(|m| m.len()).unwrap_or(0);
                    let old_len = old_file.metadata().ok().map(|m| m.len()).unwrap_or(0);
                    if new_len != old_len || self.mmap.is_none() {
                        self.file = Some(new_file);
                        self.mmap = None;
                        self.mapped_len = 0;
                    }
                }
                (Some(new_file), None) => {
                    self.file = Some(new_file);
                    self.mmap = None;
                    self.mapped_len = 0;
                }
                _ => {}
            }
        }

        if self.file.is_none() {
            self.file = OpenOptions::new().read(true).open(&self.path).ok();
            if self.file.is_none() {
                return None;
            }
        }
        let file = self.file.as_ref()?;
        let file_len = file.metadata().ok()?.len() as usize;
        if file_len < 16 {
            return None;
        }

        if self.mmap.is_none() || self.mapped_len != file_len {
            self.mmap = unsafe { MmapOptions::new().len(file_len).map(file).ok() };
            self.mapped_len = file_len;
        }
        let mmap = self.mmap.as_ref()?;

        let frame_id = u64::from_le_bytes(mmap[0..8].try_into().ok()?);
        if frame_id == 0 || frame_id == self.last_frame_id {
            return None;
        }

        let w = u32::from_le_bytes(mmap[8..12].try_into().ok()?);
        let h = u32::from_le_bytes(mmap[12..16].try_into().ok()?);
        let expected_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;

        if w < 16 || h < 16 || mmap.len() < 16 + expected_len {
            return None;
        }

        if self.scratch_buf.len() != expected_len {
            self.scratch_buf.resize(expected_len, 0);
        }
        self.scratch_buf.copy_from_slice(&mmap[16..16 + expected_len]);

        // Защита от tearing
        let frame_id_after = u64::from_le_bytes(mmap[0..8].try_into().ok()?);
        if frame_id != frame_id_after {
            return None;
        }

        self.last_frame_id = frame_id;
        Some((w, h, &self.scratch_buf))
    }
}

/// Кэш выбранного окна, чтобы не вызывать Window::all() каждый кадр
struct WindowCache {
    title: Option<String>,
    window_id: Option<u64>,
    last_refresh: Instant,
}

impl WindowCache {
    fn new() -> Self {
        Self {
            title: None,
            window_id: None,
            last_refresh: Instant::now() - Duration::from_secs(10),
        }
    }

    /// Возвращает захваченное изображение окна по кэшированному id,
    /// обновляя кэш не чаще раза в секунду или при смене title-фильтра.
    fn capture(&mut self, title: Option<&String>) -> Option<xcap::image::RgbaImage> {
        let need_refresh = self.last_refresh.elapsed() > Duration::from_secs(1)
            || self.title.as_deref() != title.map(|s| s.as_str())
            || self.window_id.is_none();

        if need_refresh {
            self.last_refresh = Instant::now();
            self.title = title.cloned();
            self.window_id = None;

            if let Some(t) = title {
                let needle = t.to_lowercase();
                if let Ok(wins) = Window::all() {
                    for w in wins {
                        if w.is_minimized().unwrap_or(true) {
                            continue;
                        }
                        if w.title()
                            .map(|wt| wt.to_lowercase().contains(&needle))
                            .unwrap_or(false)
                        {
                            if let Ok(id) = w.id() {
                                self.window_id = Some(id as u64);
                                break;
                            }
                        }
                    }
                }
            }
        }

        if let Some(id) = self.window_id {
            if let Ok(wins) = Window::all() {
                for w in wins {
                    if let Ok(wid) = w.id() {
                        if wid as u64 == id {
                            return w.capture_image().ok();
                        }
                    }
                }
            }
            self.window_id = None;
        }
        None
    }
}

/// Обёртка над энкодером с настройкой на минимальную задержку
struct VideoEncoder {
    inner: Encoder,
    width: u32,
    height: u32,
    bitrate: u32,
}

impl VideoEncoder {
    fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .set_bitrate_bps(bitrate)
            .max_frame_rate(fps as f32)
            .enable_skip_frame(false)
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate);

        let inner = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map_err(|e| format!("Encoder init error: {e:?}"))?;

        Ok(Self {
            inner,
            width,
            height,
            bitrate,
        })
    }

    fn encode(&mut self, yuv: &YUVSlices<'_>, force_idr: bool) -> Option<Bytes> {
        if force_idr {
            self.inner.force_intra_frame();
        }
        let bitstream = self.inner.encode(yuv).ok()?;
        let vec = bitstream.to_vec();
        if vec.is_empty() {
            None
        } else {
            Some(Bytes::from(vec))
        }
    }
}

fn spawn_capture_and_encode_loop(cfg: Arc<StreamConfig>, tx: broadcast::Sender<Bytes>) {
    thread::spawn(move || {
        let mut fallback_monitor: Option<Monitor> = None;
        let mut resizer = fr::Resizer::new();
        let mut shm_reader = ShmReader::new();
        let mut window_cache = WindowCache::new();
        let mut encoder: Option<VideoEncoder> = None;

        let mut cached_dst_w: u32 = 0;
        let mut cached_dst_h: u32 = 0;
        let mut dst_img_buf: Vec<u8> = Vec::new();
        let mut yuv_buf: Vec<u8> = Vec::new();
        let mut owned_capture_buf: Vec<u8> = Vec::with_capacity(0);

        while cfg.running.load(Ordering::Relaxed) {
            let target_fps = cfg.fps.load(Ordering::Relaxed).clamp(1, 144);
            let frame_duration = Duration::from_secs_f64(1.0 / target_fps as f64);
            let loop_start = Instant::now();

            if tx.receiver_count() == 0 {
                thread::sleep(Duration::from_millis(30));
                continue;
            }

            // 1. Захват кадра
            let frame_data: Option<(u32, u32, &[u8])> = if cfg.use_shared_memory.load(Ordering::Relaxed) {
                match shm_reader.read_frame() {
                    Some(data) => Some(data),
                    None => {
                        thread::sleep(Duration::from_micros(500));
                        continue;
                    }
                }
            } else {
                let title_filter = cfg.window_title.read().ok().and_then(|g| g.clone());
                let captured = if title_filter.is_some() {
                    // FIX (B): окно ищем через кэш, а не Window::all() каждый кадр
                    window_cache.capture(title_filter.as_ref())
                } else {
                    if fallback_monitor.is_none() {
                        fallback_monitor = Monitor::all()
                            .ok()
                            .and_then(|m| m.into_iter().find(|mon| mon.is_primary().unwrap_or(false)));
                    }
                    fallback_monitor.as_ref().and_then(|m| m.capture_image().ok())
                };

                match captured {
                    Some(img) if img.width() >= 16 && img.height() >= 16 => {
                        let w = img.width();
                        let h = img.height();
                        owned_capture_buf = img.into_raw();
                        Some((w, h, &owned_capture_buf))
                    }
                    _ => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
            };

            let (src_w, src_h, rgba_slice) = match frame_data {
                Some(d) => d,
                None => continue,
            };

            let max_w = cfg.max_width.load(Ordering::Relaxed).clamp(320, 3840);
            let (dst_w, dst_h) = if src_w > max_w {
                let ratio = max_w as f32 / src_w as f32;
                ((max_w / 2) * 2, (((src_h as f32 * ratio) as u32) / 2) * 2)
            } else {
                ((src_w / 2) * 2, (src_h / 2) * 2)
            };

            let target_bitrate = cfg.bitrate_bps.load(Ordering::Relaxed);

            if encoder.is_none()
                || cached_dst_w != dst_w
                || cached_dst_h != dst_h
                || encoder.as_ref().map(|e| e.bitrate) != Some(target_bitrate)
            {
                match VideoEncoder::new(dst_w, dst_h, target_fps, target_bitrate) {
                    Ok(enc) => {
                        encoder = Some(enc);
                        cached_dst_w = dst_w;
                        cached_dst_h = dst_h;
                        dst_img_buf.resize((dst_w * dst_h * 4) as usize, 0);
                        yuv_buf.resize((dst_w * dst_h * 3 / 2) as usize, 0);
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }
            }

            // 2. Масштабирование
            let resized_slice: &[u8] = if src_w == dst_w && src_h == dst_h {
                rgba_slice
            } else {
                let Ok(src_img) = fr::images::ImageRef::new(
                    src_w,
                    src_h,
                    rgba_slice,
                    fr::PixelType::U8x4,
                ) else {
                    continue;
                };
                let Ok(mut dst_img) = fr::images::Image::from_slice_u8(
                    dst_w,
                    dst_h,
                    &mut dst_img_buf,
                    fr::PixelType::U8x4,
                ) else {
                    continue;
                };
                if resizer
                    .resize(
                        &src_img,
                        &mut dst_img,
                        &fr::ResizeOptions::new()
                            .resize_alg(fr::ResizeAlg::Nearest)
                            .use_alpha(false),
                    )
                    .is_err()
                {
                    continue;
                }
                &dst_img_buf
            };

            // 3. RGBA -> YUV420p
            let w_usize = dst_w as usize;
            let h_usize = dst_h as usize;
            let y_len = w_usize * h_usize;
            let uv_len = y_len / 4;
            let (y_slice, uv_slice) = yuv_buf.split_at_mut(y_len);
            let (u_slice, v_slice) = uv_slice.split_at_mut(uv_len);

            let mut planar_yuv = YuvPlanarImageMut {
                y_plane: yuv::BufferStoreMut::Borrowed(y_slice),
                y_stride: dst_w,
                u_plane: yuv::BufferStoreMut::Borrowed(u_slice),
                u_stride: dst_w / 2,
                v_plane: yuv::BufferStoreMut::Borrowed(v_slice),
                v_stride: dst_w / 2,
                width: dst_w,
                height: dst_h,
            };

            if rgba_to_yuv420(
                &mut planar_yuv,
                resized_slice,
                dst_w * 4,
                YuvRange::Full,
                YuvStandardMatrix::Bt709,
                YuvConversionMode::Balanced,
            )
            .is_err()
            {
                continue;
            }

            let yuv_source = YUVSlices::new(
                (y_slice, u_slice, v_slice),
                (w_usize, h_usize),
                (w_usize, w_usize / 2, w_usize / 2),
            );

            // 4. Кодирование H.264
            if let Some(ref mut enc) = encoder {
                let force_idr = cfg.force_keyframe.swap(false, Ordering::Relaxed);
                if let Some(packet) = enc.encode(&yuv_source, force_idr) {
                    let _ = tx.send(packet);
                }
            }

            let elapsed = loop_start.elapsed();
            if elapsed < frame_duration {
                thread::sleep(frame_duration - elapsed);
            }
        }
    });
}

#[pyclass]
pub struct ScreenWebRTCServer {
    rt: Arc<Runtime>,
    cfg: Arc<StreamConfig>,
    video_tx: broadcast::Sender<Bytes>,
    audio_tx: broadcast::Sender<Bytes>,
    control_queue: Arc<SegQueue<String>>,
}

#[pymethods]
impl ScreenWebRTCServer {
    #[new]
    #[pyo3(signature = (fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=false))]
    pub fn new(
        fps: u32,
        max_width: u32,
        quality: u32,
        window_title: Option<String>,
        use_shared_memory: bool,
    ) -> PyResult<Self> {
        let rt = Arc::new(
            Runtime::new().map_err(|e| PyRuntimeError::new_err(format!("Tokio error: {e}")))?,
        );
        let bitrate = 1_500_000 + (quality.clamp(10, 100) * 85_000);
        let cfg = Arc::new(StreamConfig {
            fps: AtomicU32::new(fps),
            max_width: AtomicU32::new(max_width),
            bitrate_bps: AtomicU32::new(bitrate),
            running: AtomicBool::new(true),
            force_keyframe: AtomicBool::new(true),
            window_title: RwLock::new(window_title),
            use_shared_memory: AtomicBool::new(use_shared_memory),
        });

        let (video_tx, _) = broadcast::channel::<Bytes>(2);
        let (audio_tx, _) = broadcast::channel::<Bytes>(16);
        let control_queue = Arc::new(SegQueue::new());

        spawn_capture_and_encode_loop(cfg.clone(), video_tx.clone());

        Ok(Self {
            rt,
            cfg,
            video_tx,
            audio_tx,
            control_queue,
        })
    }

    pub fn push_audio_opus(&self, opus_packet: &[u8]) {
        if self.audio_tx.receiver_count() > 0 && !opus_packet.is_empty() {
            let _ = self.audio_tx.send(Bytes::copy_from_slice(opus_packet));
        }
    }

    pub fn poll_control_messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        while let Some(msg) = self.control_queue.pop() {
            messages.push(msg);
        }
        messages
    }

    #[pyo3(signature = (sdp, sdp_type, fps=60, max_width=1920, quality=80, window_title=None, use_shared_memory=None))]
    pub fn create_answer(
        &self,
        sdp: String,
        sdp_type: String,
        fps: u32,
        max_width: u32,
        quality: u32,
        window_title: Option<String>,
        use_shared_memory: Option<bool>,
    ) -> PyResult<String> {
        if sdp_type != "offer" {
            return Err(PyRuntimeError::new_err("Expected SDP type 'offer'"));
        }

        if let Some(shm) = use_shared_memory {
            self.cfg.use_shared_memory.store(shm, Ordering::Relaxed);
        }
        if let Some(title) = window_title {
            let clean = title.trim().to_string();
            if let Ok(mut guard) = self.cfg.window_title.write() {
                *guard = if clean.is_empty() { None } else { Some(clean) };
            }
        }

        self.cfg.fps.store(fps.clamp(1, 144), Ordering::Relaxed);
        self.cfg
            .max_width
            .store(max_width.clamp(320, 3840), Ordering::Relaxed);
        let bitrate = 1_500_000 + (quality.clamp(10, 100) * 85_000);
        self.cfg.bitrate_bps.store(bitrate, Ordering::Relaxed);

        let mut video_rx = self.video_tx.subscribe();
        let mut audio_rx = self.audio_tx.subscribe();
        let cfg_clone = self.cfg.clone();
        let queue_clone = self.control_queue.clone();

        let answer_sdp = self.rt.block_on(async move {
            let mut m = MediaEngine::default();

            for (pt, fmtp) in [
                (102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"),
                (104, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"),
            ] {
                m.register_codec(
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: MIME_TYPE_H264.to_owned(),
                            clock_rate: 90000,
                            channels: 0,
                            sdp_fmtp_line: fmtp.to_owned(),
                            rtcp_feedback: vec![],
                        },
                        payload_type: pt,
                        ..Default::default()
                    },
                    RTPCodecType::Video,
                )?;
            }

            m.register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                        rtcp_feedback: vec![],
                    },
                    payload_type: 111,
                    ..Default::default()
                },
                RTPCodecType::Audio,
            )?;

            let mut registry = Registry::new();
            registry = register_default_interceptors(registry, &mut m)?;

            let api = APIBuilder::new()
                .with_media_engine(m)
                .with_interceptor_registry(registry)
                .build();

            let config = RTCConfiguration {
                ice_servers: vec![RTCIceServer {
                    urls: vec![
                        "stun:stun.l.google.com:19302".to_owned(),
                        "stun:stun1.l.google.com:19302".to_owned(),
                        "stun:stun2.l.google.com:19302".to_owned(),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            };

            let pc = Arc::new(api.new_peer_connection(config).await?);

            let video_track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    ..Default::default()
                },
                "video".to_owned(),
                "rust-stream".to_owned(),
            ));
            let video_sender = pc
                .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
                .await?;

            let audio_track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    ..Default::default()
                },
                "audio".to_owned(),
                "rust-stream".to_owned(),
            ));
            let audio_sender = pc
                .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
                .await?;

            pc.on_data_channel(Box::new(move |dc| {
                let q = queue_clone.clone();
                Box::pin(async move {
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        if let Ok(text) = std::str::from_utf8(&msg.data) {
                            q.push(text.to_owned());
                        }
                        Box::pin(async {})
                    }));
                })
            }));

            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                match s {
                    RTCPeerConnectionState::Connected => {
                        let cfg_delayed = cfg_state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            cfg_delayed.force_keyframe.store(true, Ordering::Relaxed);
                        });
                    }
                    RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Closed => {
                        session_alive_state.store(false, Ordering::Relaxed);
                    }
                    _ => {}
                }
                Box::pin(async {})
            }));


            let offer = RTCSessionDescription::offer(sdp)?;
            pc.set_remote_description(offer).await?;
            cfg_clone.force_keyframe.store(true, Ordering::Relaxed);

            // FIX (A): единый флаг отмены для всех фоновых задач сессии
            let session_alive = Arc::new(AtomicBool::new(true));
            let session_alive_state = session_alive.clone();

            // отдельные клоны cfg для state-change и для video-таски
            let cfg_state = cfg_clone.clone();
            let cfg_video = cfg_clone.clone();

            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                match s {
                    RTCPeerConnectionState::Connected => {
                        let cfg_delayed = cfg_state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            cfg_delayed.force_keyframe.store(true, Ordering::Relaxed);
                        });
                    }
                    RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Closed => {
                        session_alive_state.store(false, Ordering::Relaxed);
                    }
                    _ => {}
                }
                Box::pin(async {})
            }));

            // read-таски на sender'ы под общим флагом отмены
            let alive_vr = session_alive.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1500];
                while alive_vr.load(Ordering::Relaxed) {
                    if video_sender.read(&mut buf).await.is_err() {
                        break;
                    }
                }
            });
            let alive_ar = session_alive.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1500];
                while alive_ar.load(Ordering::Relaxed) {
                    if audio_sender.read(&mut buf).await.is_err() {
                        break;
                    }
                }
            });

            // ОДИН video-спавн (второй удалить!)
            let alive_v = session_alive.clone();
            let pc_v = pc.clone();
            let video_track_v = video_track.clone();
            tokio::spawn(async move {
                while alive_v.load(Ordering::Relaxed) {
                    match video_rx.recv().await {
                        Ok(h264_data) => {
                            let fps_now = cfg_video.fps.load(Ordering::Relaxed).clamp(1, 144);
                            let sample = Sample {
                                data: h264_data,
                                duration: Duration::from_secs_f64(1.0 / fps_now as f64),
                                ..Default::default()
                            };
                            if video_track_v.write_sample(&sample).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                let _ = pc_v.close().await;
            });

            // ОДИН audio-спавн
            let alive_a = session_alive.clone();
            let audio_track_a = audio_track.clone();
            tokio::spawn(async move {
                while alive_a.load(Ordering::Relaxed) {
                    match audio_rx.recv().await {
                        Ok(opus_data) => {
                            let sample = Sample {
                                data: opus_data,
                                duration: Duration::from_millis(20),
                                ..Default::default()
                            };
                            if audio_track_a.write_sample(&sample).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });

            let answer = pc.create_answer(None).await?;
            let mut gather_complete = pc.gathering_complete_promise().await;
            pc.set_local_description(answer).await?;
            let _ = tokio::time::timeout(Duration::from_millis(250), gather_complete.recv()).await;

            let local_desc = pc
                .local_description()
                .await
                .ok_or_else(|| webrtc::Error::new("Local description is missing".to_owned()))?;
            Ok::<String, webrtc::Error>(local_desc.sdp)
        });

        answer_sdp.map_err(|e| PyRuntimeError::new_err(format!("WebRTC error: {e}")))
    }

    pub fn shutdown(&self) {
        self.cfg.running.store(false, Ordering::Relaxed);
    }
}

#[pymodule]
fn rust_video_stream(_py: Python, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<ScreenWebRTCServer>()?;
    Ok(())
}