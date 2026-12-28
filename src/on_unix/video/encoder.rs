//! Encodes screen pictures as H.264 on the processor.

use std::ffi::c_void;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode, UsageType,
    VuiConfig,
};
use openh264_sys2::{ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, SEncParamExt, SM_FIXEDSLCNUM_SLICE};

use super::I420;
use super::capture::Picture;
use super::gpu::Gpu;
use super::quality::Quality;

/// The largest picture the encoder takes.
pub const MAX_SIZE: (u32, u32) = (3840, 2160);
/// Each thread encodes a part of the picture, so a frame is ready sooner.
const MAX_THREADS: usize = 4;

pub struct Encoder {
    inner: openh264::encoder::Encoder,
    settings: SEncParamExt,
    quality: Quality,
    picture: I420,
    /// The `Picture::colour` of what `picture` holds, or nothing at the start.
    holds: Option<Option<[u8; 3]>>,
}

impl Encoder {
    pub fn new(_gpu: &Gpu, size: (u32, u32), fps: u32, bits_per_second: u32) -> Result<Self> {
        ensure!(
            size.0.max(size.1) <= MAX_SIZE.0 && size.0.min(size.1) <= MAX_SIZE.1,
            "this screen is too big to share: {} \u{d7} {}",
            size.0,
            size.1
        );
        let config = EncoderConfig::new()
            // Finds text that scrolls or moves, which makes frames many times smaller.
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Low)
            // `Quality` takes care of that.
            .rate_control_mode(RateControlMode::Off)
            .bitrate(BitRate::from_bps(bits_per_second))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .skip_frames(false)
            // Viewers ask for a keyframe when they need one.
            .intra_frame_period(IntraFramePeriod::auto())
            // Neither exists for screens.
            .adaptive_quantization(false)
            .background_detection(false)
            .vui(VuiConfig::bt709());
        let inner = openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("couldn't start the video encoder")?;
        let mut encoder = Self {
            inner,
            settings: SEncParamExt::default(),
            quality: Quality::new(size, bits_per_second, Instant::now()),
            picture: I420::default(),
            holds: None,
        };
        // Its settings only exist after a first frame, which nobody gets to see.
        encoder.picture.fill(size, [0; 3]);
        encoder
            .inner
            .encode(&encoder.picture)
            .context("couldn't start the video encoder")?;
        encoder.use_threads()?;
        Ok(encoder)
    }

    pub fn encode(&mut self, picture: &Picture, keyframe: bool) -> Result<Vec<u8>> {
        let everything = self.holds.replace(picture.colour()) != Some(picture.colour());
        let changed = picture.copy_to(&mut self.picture, everything);
        let step = self.quality.next(keyframe, changed, Instant::now());
        self.settings.sSpatialLayers[0].iDLayerQp = step;
        self.apply_settings()?;
        if keyframe {
            self.inner.force_intra_frame();
        }
        let data = self
            .inner
            .encode(&self.picture)
            .context("couldn't encode the screen")?
            .to_vec();
        self.quality.made(data.len());
        Ok(data)
    }

    pub fn set_bitrate(&mut self, bits_per_second: u32) {
        self.quality.set_bitrate(bits_per_second);
    }

    fn use_threads(&mut self) -> Result<()> {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let threads = (cores / 2).clamp(1, MAX_THREADS) as u16;
        let settings: *mut c_void = (&raw mut self.settings).cast();
        let result = unsafe {
            let api = self.inner.raw_api();
            api.get_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, settings)
        };
        ensure!(
            result == 0,
            "couldn't read the encoder's settings: {result}"
        );
        self.settings.iMultipleThreadIdc = threads;
        let slices = &mut self.settings.sSpatialLayers[0].sSliceArgument;
        slices.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
        slices.uiSliceNum = threads.into();
        self.apply_settings()
    }

    fn apply_settings(&mut self) -> Result<()> {
        let settings: *mut c_void = (&raw mut self.settings).cast();
        let result = unsafe {
            let api = self.inner.raw_api();
            api.set_option(ENCODER_OPTION_SVC_ENCODE_PARAM_EXT, settings)
        };
        ensure!(result == 0, "the encoder refused its settings: {result}");
        Ok(())
    }
}
