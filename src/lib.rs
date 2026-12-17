use bytes::Bytes;
use fast_image_resize as fr;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use scrap::{Capturer, Display};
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
use yuv::{bgra_to_yuv420, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix};




struct StreamConfig {
    fps: AtomicU32,
    max_width: AtomicU32,
    bitrate_bps: AtomicU32,
    running: AtomicBool,
    force_keyframe: AtomicBool,
}





fn spawn_capture_and_encode_loop(cfg: Arc<StreamConfig>, tx: broadcast::Sender<Bytes>) {
    thread::spawn(move || {
        let display = Display::primary().expect("Не удалось найти основной монитор");
        let mut capturer = Capturer::new(display).expect("Ошибка инициализации DXGI Capturer");
        let src_w = capturer.width();
        let src_h = capturer.height();

        let mut resizer = fr::Resizer::new();
        let mut encoder: Option<Encoder> = None;
        let mut enc_w: u32 = 0;
        let mut enc_h: u32 = 0;
        let mut enc_bitrate: u32 = 0;

        while cfg.running.load(Ordering::Relaxed) {
            let target_fps = cfg.fps.load(Ordering::Relaxed).clamp(1, 144);
            let frame_duration = Duration::from_secs_f64(1.0 / target_fps as f64);
            let loop_start = Instant::now();

            static DEBUG_ONCE: AtomicBool = AtomicBool::new(false);
            let do_dbg = !DEBUG_ONCE.swap(true, Ordering::Relaxed);
            
            if tx.receiver_count() == 0 {
                thread::sleep(Duration::from_millis(50));
                continue;
            }

            let frame_data = match capturer.frame() {
                Ok(buffer) => buffer,
                Err(ref e) if e.kind() == WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };

            let max_w = cfg.max_width.load(Ordering::Relaxed).clamp(320, 3840);
            let (dst_w, dst_h) = if src_w as u32 > max_w {
                let ratio = max_w as f32 / src_w as f32;
                let w = (max_w / 2) * 2;
                let h = (((src_h as f32 * ratio) as u32) / 2) * 2;
                (w, h)
            } else {
                (((src_w as u32) / 2) * 2, ((src_h as u32) / 2) * 2)
            };

            let target_bitrate = cfg.bitrate_bps.load(Ordering::Relaxed);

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
            // 1. Масштабирование BGRA через SIMD (fast_image_resize 5.5)
            let stride = frame_data.len() / src_h;
            let mut tight_bgra = vec![0u8; src_w * src_h * 4];
            for y in 0..src_h {
                let src_row = &frame_data[y * stride..y * stride + src_w * 4];
                let dst_row = &mut tight_bgra[y * src_w * 4..(y + 1) * src_w * 4];
                dst_row.copy_from_slice(src_row);
            }

            let src_img = fr::images::Image::from_vec_u8(
                src_w as u32,
                src_h as u32,
                tight_bgra,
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
            let resized_bgra = dst_img.into_vec();
            if do_dbg {
                let non_zero = resized_bgra.iter().filter(|&&b| b > 0).count();
                println!("[DBG 1] resized_bgra non-zero bytes: {} / {}", non_zero, resized_bgra.len());
            }

            // 2. Конвертация BGRA -> YUV420p (yuv 0.8.23)
            let mut planar_yuv = YuvPlanarImageMut::<u8>::alloc(
                dst_w,
                dst_h,
                yuv::YuvChromaSubsampling::Yuv420,
            );

            bgra_to_yuv420(
                &mut planar_yuv,
                &resized_bgra,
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
            if do_dbg {
                let y_non_zero = yuv_buf[..w_usize * h_usize].iter().filter(|&&b| b > 16).count();
                println!("[DBG 2] y_plane pixels > 16: {} / {}", y_non_zero, w_usize * h_usize);
            }
            let yuv_source = YUVBuffer::from_vec(yuv_buf, w_usize, h_usize);

            // 3. Кодирование в H.264
            if let Some(ref mut enc) = encoder {
                if cfg.force_keyframe.swap(false, Ordering::Relaxed) {
                    enc.force_intra_frame();
                }
                if let Ok(bitstream) = enc.encode(&yuv_source) {
                    let vec = bitstream.to_vec();
                    if !vec.is_empty() {
                        static SAVED: AtomicBool = AtomicBool::new(false);
                        if vec.len() > 10_000 && !SAVED.swap(true, Ordering::Relaxed) {
                            let _ = std::fs::write("test_frame.h264", &vec);
                            println!("[RUST] Сохранён test_frame.h264 ({} байт)", vec.len());
                        }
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
    #[pyo3(signature = (fps=60, max_width=1920, quality=80))]
    pub fn new(fps: u32, max_width: u32, quality: u32) -> PyResult<Self> {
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
        });

        let (tx, _) = broadcast::channel::<Bytes>(8);
        spawn_capture_and_encode_loop(cfg.clone(), tx.clone());

        Ok(Self { rt, cfg, tx })
    }

    #[pyo3(signature = (sdp, sdp_type, fps=60, max_width=1920, quality=80))]
    pub fn create_answer(
        &self,
        sdp: String,
        sdp_type: String,
        fps: u32,
        max_width: u32,
        quality: u32,
    ) -> PyResult<String> {
        if sdp_type != "offer" {
            return Err(PyRuntimeError::new_err("Expected SDP type 'offer'"));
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
                    urls: vec!["stun:stun.l.google.com:19302".to_owned(), "stun:stun1.l.google.com:19302".to_owned(),"stun:stun2.l.google.com:19302".to_owned(),],
                    ..Default::default()
                }],
                ..Default::default()
            };

            let pc = Arc::new(api.new_peer_connection(config).await?);

            

            
            // 1. СНАЧАЛА создаём и добавляем H.264 трек в PeerConnection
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

            // 2. ЗАТЕМ принимаем offer от браузера (webrtc-rs привяжет трек к трансиверу из offer)
            let offer = RTCSessionDescription::offer(sdp)?;
            pc.set_remote_description(offer).await?;

            // 3. Запрашиваем ключевой кадр и запускаем отправку
            cfg_clone.force_keyframe.store(true, Ordering::Relaxed);


            // 4. Читаем RTCP и запускаем отправку H.264 кадров
            tokio::spawn(async move {
                let mut rtcp_buf = vec![0u8; 1500];
                while let Ok((_, _)) = rtp_sender.read(&mut rtcp_buf).await {}
            });


            let connected = Arc::new(AtomicBool::new(true));
            let connected_clone = connected.clone();
            let cfg_for_state = cfg_clone.clone(); // <-- клонируем ссылку на StreamConfig

            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                println!("[RUST] WebRTC state: {:?}", s);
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
                    // Замените цикл с split_annex_b (строки 319–338) на простую отправку целого кадра:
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

            // 5. Формируем answer и ждём ICE-кандидатов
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
fn rust_screen_stream(_py: Python, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<ScreenWebRTCServer>()?;
    Ok(())
}
