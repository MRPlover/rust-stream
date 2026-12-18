use bytes::Bytes;
use fast_image_resize as fr;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

use std::io::ErrorKind::WouldBlock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::APIBuilder;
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
use yuv::{rgba_to_yuv420, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};


use memmap2::MmapOptions;
use std::fs::OpenOptions;


use std::sync::RwLock;
use xcap::{Monitor, Window};

struct StreamConfig {
    fps: AtomicU32,
    max_width: AtomicU32,
    bitrate_bps: AtomicU32,
    running: AtomicBool,
    force_keyframe: AtomicBool,
    window_title: RwLock<Option<String>>,
    use_shared_memory: AtomicBool,
}

fn spawn_capture_and_encode_loop(cfg: Arc<StreamConfig>, tx: broadcast::Sender<Bytes>) {
    thread::spawn(move || {
        let mut fallback_monitor: Option<Monitor> = None;
        let mut resizer = fr::Resizer::new();
        let mut encoder: Option<Encoder> = None;
        let mut enc_w: u32 = 0;
        let mut enc_h: u32 = 0;
        let mut enc_bitrate: u32 = 0;

        let shm_path = std::env::temp_dir().join("unity_webrtc_shm.bin");
        let mut last_shm_frame_id: u64 = 0;

        while cfg.running.load(Ordering::Relaxed) {
            let target_fps = cfg.fps.load(Ordering::Relaxed).clamp(1, 144);
            let frame_duration = Duration::from_secs_f64(1.0 / target_fps as f64);
            let loop_start = Instant::now();

            // Если зрителей нет — спим и не нагружаем CPU/GPU
            if tx.receiver_count() == 0 {
                thread::sleep(Duration::from_millis(50));
                continue;
            }

            // 1. Получение кадра (Shared Memory из Unity -> Окно по заголовку -> Весь монитор)
            let (src_w, src_h, rgba_bytes) = if cfg.use_shared_memory.load(Ordering::Relaxed) {
                let file = match OpenOptions::new().read(true).write(true).open(&shm_path) {
                    Ok(f) => f,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                };

                if file.metadata().map(|m| m.len()).unwrap_or(0) < 16 {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }

                let mmap = match unsafe { MmapOptions::new().map(&file) } {
                    Ok(m) => m,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };

                let frame_id = u64::from_le_bytes(mmap[0..8].try_into().unwrap());
                if frame_id == 0 || frame_id == last_shm_frame_id {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }

                let w = u32::from_le_bytes(mmap[8..12].try_into().unwrap());
                let h = u32::from_le_bytes(mmap[12..16].try_into().unwrap());
                let expected_len = (w as usize) * (h as usize) * 4;

                if w < 16 || h < 16 || mmap.len() < 16 + expected_len {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                let mut buf = vec![0u8; expected_len];
                buf.copy_from_slice(&mmap[16..16 + expected_len]);

                // Проверяем, что Unity не перезаписала кадр в момент чтения (защита от tearing)
                let frame_id_after = u64::from_le_bytes(mmap[0..8].try_into().unwrap());
                if frame_id != frame_id_after {
                    continue;
                }

                last_shm_frame_id = frame_id;
                (w, h, buf)
            } else {
                let title_filter = cfg.window_title.read().unwrap().clone();

                let captured = if let Some(ref title_sub) = title_filter {
                    let needle = title_sub.to_lowercase();
                    let target_win = Window::all().ok().and_then(|wins| {
                        wins.into_iter().find(|w| {
                            !w.is_minimized().unwrap_or(true)
                                && w.title()
                                    .map(|t| t.to_lowercase().contains(&needle))
                                    .unwrap_or(false)
                        })
                    });

                    match target_win.and_then(|w| w.capture_image().ok()) {
                        Some(img) => img,
                        None => {
                            thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    }
                } else {
                    if fallback_monitor.is_none() {
                        fallback_monitor = Monitor::all().ok().and_then(|m| {
                            m.into_iter().find(|mon| mon.is_primary().unwrap_or(false))
                        });
                    }

                    match fallback_monitor.as_ref().and_then(|m| m.capture_image().ok()) {
                        Some(img) => img,
                        None => {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                    }
                };

                let w = captured.width();
                let h = captured.height();
                if w < 16 || h < 16 {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                (w, h, captured.into_raw())
            };

            let max_w = cfg.max_width.load(Ordering::Relaxed).clamp(320, 3840);
            let (dst_w, dst_h) = if src_w > max_w {
                let ratio = max_w as f32 / src_w as f32;
                let w = (max_w / 2) * 2;
                let h = (((src_h as f32 * ratio) as u32) / 2) * 2;
                (w, h)
            } else {
                ((src_w / 2) * 2, (src_h / 2) * 2)
            };

            let target_bitrate = cfg.bitrate_bps.load(Ordering::Relaxed);

            // Пересоздаём H.264 энкодер при изменении разрешения или битрейта
            if encoder.is_none() || enc_w != dst_w || enc_h != dst_h || enc_bitrate != target_bitrate {
                let config = EncoderConfig::new()
                    .set_bitrate_bps(target_bitrate)
                    .max_frame_rate(target_fps as f32)
                    .enable_skip_frame(false);

                encoder = Some(
                    Encoder::with_api_config(openh264::OpenH264API::from_source(), config).unwrap(),
                );
                enc_w = dst_w;
                enc_h = dst_h;
                enc_bitrate = target_bitrate;
            }

            // 2. SIMD-масштабирование RGBA без умножения на альфа-канал
            let src_img = fr::images::Image::from_vec_u8(
                src_w,
                src_h,
                rgba_bytes,
                fr::PixelType::U8x4,
            )
            .unwrap();

            let mut dst_img = fr::images::Image::new(dst_w, dst_h, fr::PixelType::U8x4);
            resizer
                .resize(
                    &src_img,
                    &mut dst_img,
                    &fr::ResizeOptions::new().use_alpha(false),
                )
                .unwrap();
            let resized_rgba = dst_img.into_vec();

            // 3. Конвертация RGBA -> YUV420p (SIMD)
            let mut planar_yuv = YuvPlanarImageMut::<u8>::alloc(
                dst_w,
                dst_h,
                yuv::YuvChromaSubsampling::Yuv420,
            );

            rgba_to_yuv420(
                &mut planar_yuv,
                &resized_rgba,
                dst_w * 4,
                YuvRange::Full,
                YuvStandardMatrix::Bt709,
                YuvConversionMode::Balanced,
            )
            .unwrap();

            let w_usize = dst_w as usize;
            let h_usize = dst_h as usize;
            let mut yuv_buf = Vec::with_capacity(w_usize * h_usize * 3 / 2);

            let y_plane = planar_yuv.y_plane.borrow();
            let y_stride = planar_yuv.y_stride as usize;
            for row in 0..h_usize {
                yuv_buf.extend_from_slice(&y_plane[row * y_stride..row * y_stride + w_usize]);
            }

            let u_plane = planar_yuv.u_plane.borrow();
            let u_stride = planar_yuv.u_stride as usize;
            for row in 0..(h_usize / 2) {
                yuv_buf.extend_from_slice(&u_plane[row * u_stride..row * u_stride + (w_usize / 2)]);
            }

            let v_plane = planar_yuv.v_plane.borrow();
            let v_stride = planar_yuv.v_stride as usize;
            for row in 0..(h_usize / 2) {
                yuv_buf.extend_from_slice(&v_plane[row * v_stride..row * v_stride + (w_usize / 2)]);
            }

            let yuv_source = YUVBuffer::from_vec(yuv_buf, w_usize, h_usize);

            // 4. Кодирование в H.264 и рассылка всем подписчикам
            if let Some(ref mut enc) = encoder {
                if cfg.force_keyframe.swap(false, Ordering::Relaxed) {
                    enc.force_intra_frame();
                }
                if let Ok(bitstream) = enc.encode(&yuv_source) {
                    let vec = bitstream.to_vec();
                    if !vec.is_empty() {
                        let _ = tx.send(Bytes::from(vec));
                    }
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
    tx: broadcast::Sender<Bytes>,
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

        let (tx, _) = broadcast::channel::<Bytes>(8);
        spawn_capture_and_encode_loop(cfg.clone(), tx.clone());

        Ok(Self { rt, cfg, tx })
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
            *self.cfg.window_title.write().unwrap() =
                if clean.is_empty() { None } else { Some(clean) };
        }

        self.cfg.fps.store(fps.clamp(1, 144), Ordering::Relaxed);
        self.cfg
            .max_width
            .store(max_width.clamp(320, 3840), Ordering::Relaxed);
        let bitrate = 1_500_000 + (quality.clamp(10, 100) * 85_000);
        self.cfg.bitrate_bps.store(bitrate, Ordering::Relaxed);

        let mut rx = self.tx.subscribe();
        let cfg_clone = self.cfg.clone();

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

            let mut registry = Registry::new();
            registry = register_default_interceptors(registry, &mut m)?;

            let api = APIBuilder::new()
                .with_media_engine(m)
                .with_interceptor_registry(registry)
                .build();

            let config = RTCConfiguration {
                ice_servers: vec![RTCIceServer {
                    urls: vec!["stun:stun.l.google.com:19302".to_owned(), "stun:stun1.l.google.com:19302".to_owned(), "stun:stun2.l.google.com:19302".to_owned()],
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
                "rust-screen".to_owned(),
            ));

            let rtp_sender = pc
                .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
                .await?;

            let offer = RTCSessionDescription::offer(sdp)?;
            pc.set_remote_description(offer).await?;

            cfg_clone.force_keyframe.store(true, Ordering::Relaxed);

            tokio::spawn(async move {
                let mut rtcp_buf = vec![0u8; 1500];
                while let Ok((_, _)) = rtp_sender.read(&mut rtcp_buf).await {}
            });

            let connected = Arc::new(AtomicBool::new(true));
            let connected_clone = connected.clone();
            let cfg_for_state = cfg_clone.clone();

            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                if s == RTCPeerConnectionState::Connected {
                    let cfg_delayed = cfg_for_state.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        cfg_delayed.force_keyframe.store(true, Ordering::Relaxed);
                    });
                } else if matches!(
                    s,
                    RTCPeerConnectionState::Failed
                        | RTCPeerConnectionState::Disconnected
                        | RTCPeerConnectionState::Closed
                ) {
                    connected_clone.store(false, Ordering::Relaxed);
                }
                Box::pin(async {})
            }));

            let track_clone = video_track.clone();
            let pc_clone = pc.clone();
            tokio::spawn(async move {
                while connected.load(Ordering::Relaxed) {
                    match rx.recv().await {
                        Ok(h264_data) => {
                            let fps_now = cfg_clone.fps.load(Ordering::Relaxed).clamp(1, 144);
                            let sample = Sample {
                                data: h264_data,
                                duration: Duration::from_secs_f64(1.0 / fps_now as f64),
                                ..Default::default()
                            };
                            if track_clone.write_sample(&sample).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                let _ = pc_clone.close().await;
            });

            let answer = pc.create_answer(None).await?;
            let mut gather_complete = pc.gathering_complete_promise().await;
            pc.set_local_description(answer).await?;
            let _ = tokio::time::timeout(Duration::from_secs(1), gather_complete.recv()).await;

            let local_desc = pc.local_description().await.unwrap();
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
