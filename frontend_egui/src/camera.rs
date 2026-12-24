//! The host's camera, for the video input of a Quadra 840AV
//!
//! The camera runs in a thread of its own, while the Mac captures: opening it takes a while, and
//! may ask the user for access. The latest picture waits for the emulator to take it, scaled to
//! the size the Mac's scaler is set to.

use std::sync::Arc;

use snow_core::mac::quadra::video_in::VideoSource;

#[cfg(feature = "camera")]
mod host {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use anyhow::{Result, anyhow};
    use nokhwa::Camera;
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{
        CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType,
    };
    use snow_core::mac::quadra::video_in::VideoSource;

    /// The formats that need no JPEG decoder
    const FORMATS: &[FrameFormat] = &[
        FrameFormat::YUYV,
        FrameFormat::NV12,
        FrameFormat::RAWRGB,
        FrameFormat::RAWBGR,
        FrameFormat::GRAY,
    ];

    /// A picture: width, height and its RGB bytes
    type Picture = (usize, usize, Vec<u8>);

    #[derive(Default)]
    struct Shared {
        /// The Mac captures
        wanted: AtomicBool,
        /// The source is gone: the thread ends
        quit: AtomicBool,
        latest: Mutex<Option<Picture>>,
    }

    pub struct CameraSource {
        shared: Arc<Shared>,
    }

    impl CameraSource {
        pub fn new() -> Self {
            let shared = Arc::new(Shared::default());
            let thread_shared = shared.clone();
            thread::Builder::new()
                .name("camera".into())
                .spawn(move || run(&thread_shared))
                .expect("Failed to start the camera thread");
            Self { shared }
        }
    }

    impl Drop for CameraSource {
        fn drop(&mut self) {
            self.shared.quit.store(true, Ordering::Release);
        }
    }

    fn open() -> Result<Camera> {
        let request = RequestedFormat::with_formats(
            RequestedFormatType::Closest(CameraFormat::new_from(640, 480, FrameFormat::YUYV, 30)),
            FORMATS,
        );
        let mut camera =
            Camera::new(CameraIndex::Index(0), request).map_err(|e| anyhow!("{}", e))?;
        camera.open_stream().map_err(|e| anyhow!("{}", e))?;
        log::info!(
            "Camera: {} at {}",
            camera.info().human_name(),
            camera.camera_format()
        );
        Ok(camera)
    }

    /// Opens the camera while the Mac captures, and keeps its latest picture
    fn run(shared: &Shared) {
        let mut camera: Option<Camera> = None;
        let mut failed = false;
        while !shared.quit.load(Ordering::Acquire) {
            if !shared.wanted.load(Ordering::Acquire) {
                if let Some(mut c) = camera.take() {
                    let _ = c.stop_stream();
                    *shared.latest.lock().unwrap() = None;
                }
                failed = false;
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            let Some(c) = camera.as_mut() else {
                // Tried once each time the Mac starts capturing
                if !failed {
                    match open() {
                        Ok(c) => camera = Some(c),
                        Err(e) => {
                            log::error!("Camera: {:#}", e);
                            failed = true;
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            };
            match c.frame().and_then(|f| f.decode_image::<RgbFormat>()) {
                Ok(image) => {
                    let (w, h) = (image.width() as usize, image.height() as usize);
                    *shared.latest.lock().unwrap() = Some((w, h, image.into_raw()));
                }
                Err(e) => {
                    log::error!("Camera: {}", e);
                    camera = None;
                    failed = true;
                }
            }
        }
    }

    impl VideoSource for CameraSource {
        fn set_active(&self, active: bool) {
            self.shared.wanted.store(active, Ordering::Release);
        }

        fn grab(&self, width: usize, height: usize, out: &mut [u32]) -> bool {
            let latest = self.shared.latest.lock().unwrap();
            let Some((w, h, rgb)) = latest.as_ref() else {
                return false;
            };
            // The nearest pixel
            for (y, row) in out.chunks_exact_mut(width).take(height).enumerate() {
                let sy = y * h / height;
                for (x, px) in row.iter_mut().enumerate() {
                    let i = (sy * w + x * w / width) * 3;
                    *px = u32::from(rgb[i]) << 16
                        | u32::from(rgb[i + 1]) << 8
                        | u32::from(rgb[i + 2]);
                }
            }
            drop(latest);
            true
        }
    }

    /// Asks for access to the camera, on macOS, ahead of its first use
    pub fn initialize() {
        nokhwa::nokhwa_initialize(|granted| {
            log::info!(
                "Camera access {}",
                if granted { "granted" } else { "denied" }
            );
        });
    }
}

/// Whether this build can use a camera
pub fn available() -> bool {
    cfg!(feature = "camera")
}

/// The host's default camera
pub fn source() -> Option<Arc<dyn VideoSource>> {
    #[cfg(feature = "camera")]
    {
        host::initialize();
        Some(Arc::new(host::CameraSource::new()))
    }
    #[cfg(not(feature = "camera"))]
    None
}
