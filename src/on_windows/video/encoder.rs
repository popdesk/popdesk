use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use super::convert::{Converter, Direction};
use super::gpu::{Gpu, Reader};
use super::pack;
use super::software::{SoftwareEncoder, bgra_to_nv12};
use crate::h264::starts_with_keyframe_without_header;

/// Far longer than any healthy encoder needs, so hitting it means it's stuck.
const STUCK_AFTER: Duration = Duration::from_millis(500);
/// Viewers ask for a keyframe when they need one, so regular ones are rare.
const KEYFRAME_EVERY_SECONDS: u32 = 60;

/// Encodes screen pictures as H.264, with the best method this PC has.
pub struct Encoder {
    gpu: Gpu,
    size: (u32, u32),
    fps: u32,
    bits_per_second: u32,
    method: Method,
}

enum Method {
    Hardware {
        encoder: HardwareEncoder,
        to_video: Converter,
        nv12: ID3D11Texture2D,
    },
    Software {
        encoder: SoftwareEncoder,
        reader: Reader,
        nv12: Vec<u8>,
        /// Why the hardware isn't used.
        reason: String,
    },
}

impl Encoder {
    pub fn new(gpu: &Gpu, size: (u32, u32), fps: u32, bits_per_second: u32) -> Result<Self> {
        let method = match Method::hardware(gpu, size, fps, bits_per_second) {
            Ok(method) => method,
            Err(error) => Method::software(gpu, size, fps, bits_per_second, format!("{error:#}"))?,
        };
        Ok(Self {
            gpu: gpu.clone(),
            size,
            fps,
            bits_per_second,
            method,
        })
    }

    /// Encodes a BGRA picture and returns H.264 with start codes. If the hardware
    /// fails, this continues in software from a fresh keyframe.
    pub fn encode(&mut self, picture: &ID3D11Texture2D, mut keyframe: bool) -> Result<Vec<u8>> {
        if let Method::Hardware {
            encoder,
            to_video,
            nv12,
        } = &mut self.method
        {
            let result = to_video
                .convert(picture, 0, nv12)
                .and_then(|()| encoder.encode(nv12, keyframe));
            match result {
                Ok(data) => return Ok(data),
                Err(error) => {
                    self.switch_to_software(format!("{error:#}"))?;
                    keyframe = true;
                }
            }
        }
        let Method::Software {
            encoder,
            reader,
            nv12,
            ..
        } = &mut self.method
        else {
            unreachable!("hardware either returned or was replaced");
        };
        let size = (self.size.0 as usize, self.size.1 as usize);
        reader.read(&self.gpu, picture, |bgra, pitch| {
            bgra_to_nv12(bgra, pitch, size, nv12);
        })?;
        encoder.encode(nv12, keyframe)
    }

    pub fn switch_to_software(&mut self, reason: String) -> Result<()> {
        self.method =
            Method::software(&self.gpu, self.size, self.fps, self.bits_per_second, reason)?;
        Ok(())
    }

    /// Takes effect on the next frame, without a restart or a keyframe.
    pub fn set_bitrate(&mut self, bits_per_second: u32) {
        self.bits_per_second = bits_per_second;
        let codec = match &self.method {
            Method::Hardware { encoder, .. } => &encoder.codec,
            Method::Software { encoder, .. } => &encoder.codec,
        };
        apply_bitrate(codec, self.fps, bits_per_second);
    }

    pub fn description(&self) -> String {
        match &self.method {
            Method::Hardware { encoder, .. } => encoder.name.clone(),
            Method::Software { reason, .. } => format!("Windows software encoder ({reason})"),
        }
    }
}

impl Method {
    fn hardware(gpu: &Gpu, size: (u32, u32), fps: u32, bits_per_second: u32) -> Result<Self> {
        Ok(Self::Hardware {
            encoder: HardwareEncoder::new(gpu, size, fps, bits_per_second)?,
            to_video: Converter::new(gpu, Direction::ToVideo, size, size)?,
            nv12: gpu.texture(size, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?,
        })
    }

    fn software(
        gpu: &Gpu,
        size: (u32, u32),
        fps: u32,
        bits_per_second: u32,
        reason: String,
    ) -> Result<Self> {
        Ok(Self::Software {
            encoder: SoftwareEncoder::new(size, fps, bits_per_second)?,
            reader: Reader::new(gpu, size)?,
            nv12: Vec::new(),
            reason,
        })
    }
}

/// Tunes an encoder for the lowest delay. Encoders support different subsets of
/// these, so each one is best effort.
pub fn apply_settings(codec: &ICodecAPI, fps: u32, bits_per_second: u32) {
    let set = |setting: &GUID, value: VARIANT| {
        let _ = unsafe { codec.SetValue(setting, &value) };
    };
    set(&CODECAPI_AVLowLatencyMode, true.into());
    let constant = eAVEncCommonRateControlMode_CBR.0 as u32;
    set(&CODECAPI_AVEncCommonRateControlMode, constant.into());
    // B-frames need future frames, which would mean waiting for them.
    set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
    set(
        &CODECAPI_AVEncMPVGOPSize,
        (fps * KEYFRAME_EVERY_SECONDS).into(),
    );
    apply_bitrate(codec, fps, bits_per_second);
}

fn apply_bitrate(codec: &ICodecAPI, fps: u32, bits_per_second: u32) {
    // Room for about 3 frames: a big change can't clog the network for long.
    let room = bits_per_second / fps * 3;
    unsafe {
        let _ = codec.SetValue(&CODECAPI_AVEncCommonBufferSize, &room.into());
        let _ = codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bits_per_second.into());
    }
}

pub fn video_type(format: &GUID, (width, height): (u32, u32), fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, format)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

pub fn encoded_type(
    size: (u32, u32),
    fps: u32,
    bits_per_second: u32,
    profile: eAVEncH264VProfile,
) -> Result<IMFMediaType> {
    let kind = video_type(&MFVideoFormat_H264, size, fps)?;
    unsafe {
        kind.SetUINT32(&MF_MT_AVG_BITRATE, bits_per_second)?;
        kind.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
    }
    Ok(kind)
}

/// The graphics card's H.264 encoder, set up to return each frame immediately.
struct HardwareEncoder {
    name: String,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    input: u32,
    output: u32,
    fps: u32,
    frames: i64,
    wants_input: u32,
    has_output: u32,
}

impl HardwareEncoder {
    fn new(gpu: &Gpu, size: (u32, u32), fps: u32, bits_per_second: u32) -> Result<Self> {
        let mut last_error = None;
        for activate in hardware_encoders(gpu)? {
            match Self::configure(gpu, &activate, size, fps, bits_per_second) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) => Err(error.context(format!("{} can't encode this screen", gpu.name))),
            None => bail!("{} has no H.264 encoder", gpu.name),
        }
    }

    fn configure(
        gpu: &Gpu,
        activate: &IMFActivate,
        size: (u32, u32),
        fps: u32,
        bits_per_second: u32,
    ) -> Result<Self> {
        let manager = gpu.manager.as_ref().context("no video hardware")?;
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .context("encoder wouldn't start")?;
            transform
                .GetAttributes()?
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .context("encoder wouldn't unlock")?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder refused the graphics device")?;

            let (mut input, mut output) = ([0], [0]);
            if transform.GetStreamIDs(&mut input, &mut output).is_err() {
                // Encoders with fixed streams don't implement this. They use 0.
                (input, output) = ([0], [0]);
            }

            let codec: ICodecAPI = transform.cast().context("encoder has no settings")?;
            apply_settings(&codec, fps, bits_per_second);

            let encoded = encoded_type(size, fps, bits_per_second, eAVEncH264VProfile_High)?;
            transform
                .SetOutputType(output[0], &encoded, 0)
                .context("encoder refused H.264 at this size")?;
            transform
                .SetInputType(input[0], &video_type(&MFVideoFormat_NV12, size, fps)?, 0)
                .context("encoder refused NV12 frames")?;

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("encoder wouldn't begin")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("encoder wouldn't start the stream")?;

            Ok(Self {
                name: friendly_name(activate),
                events: transform.cast()?,
                transform,
                codec,
                input: input[0],
                output: output[0],
                fps,
                frames: 0,
                wants_input: 0,
                has_output: 0,
            })
        }
    }

    /// Encodes an NV12 texture and returns H.264 with start codes.
    /// The texture can be reused as soon as this returns.
    fn encode(&mut self, frame: &ID3D11Texture2D, keyframe: bool) -> Result<Vec<u8>> {
        self.wait(|e| e.wants_input > 0)?;
        unsafe {
            if keyframe {
                self.codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, frame, 0, false)?;
            buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let duration = 10_000_000 / i64::from(self.fps);
            sample.SetSampleTime(self.frames * duration)?;
            sample.SetSampleDuration(duration)?;
            self.transform.ProcessInput(self.input, &sample, 0)?;
        }
        self.wants_input -= 1;
        self.frames += 1;

        let mut data = loop {
            self.wait(|e| e.has_output > 0)?;
            self.has_output -= 1;
            if let Some(data) = self.take_output()? {
                break data;
            }
        };
        if starts_with_keyframe_without_header(&data) {
            data.splice(0..0, self.stream_header()?);
        }
        Ok(data)
    }

    fn wait(&mut self, ready: impl Fn(&Self) -> bool) -> Result<()> {
        let started = Instant::now();
        loop {
            self.read_events()?;
            if ready(self) {
                return Ok(());
            }
            if started.elapsed() > STUCK_AFTER {
                bail!("the video encoder stopped responding");
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn read_events(&mut self) -> Result<()> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(error) => return Err(error).context("the video encoder failed"),
            };
            unsafe {
                event
                    .GetStatus()?
                    .ok()
                    .context("the video encoder failed")?
            };
            let kind = unsafe { event.GetType()? } as i32;
            if kind == METransformNeedInput.0 {
                self.wants_input += 1;
            } else if kind == METransformHaveOutput.0 {
                self.has_output += 1;
            }
        }
    }

    /// Returns `None` when the encoder wants its output format confirmed first.
    /// Intel's does this once, on the first frame. The data follows.
    fn take_output(&mut self) -> Result<Option<Vec<u8>>> {
        unsafe {
            let info = self.transform.GetOutputStreamInfo(self.output)?;
            let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
            let sample = if info.dwFlags & provides == 0 {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                Some(sample)
            } else {
                None
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output,
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            };
            let mut status = 0;
            let result =
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
            let sample = ManuallyDrop::into_inner(output.pSample);
            ManuallyDrop::drop(&mut output.pEvents);
            if let Err(error) = &result
                && error.code() == MF_E_TRANSFORM_STREAM_CHANGE
            {
                let format = self.transform.GetOutputAvailableType(self.output, 0)?;
                self.transform.SetOutputType(self.output, &format, 0)?;
                return Ok(None);
            }
            result.context("the video encoder returned an error")?;
            read_bytes(&sample.context("the video encoder returned nothing")?).map(Some)
        }
    }

    fn stream_header(&self) -> Result<Vec<u8>> {
        unsafe {
            let kind = self.transform.GetOutputCurrentType(self.output)?;
            let mut header = vec![0; kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
            kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
            Ok(header)
        }
    }
}

fn hardware_encoders(gpu: &Gpu) -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut filter = None;
        MFCreateAttributes(&mut filter, 1)?;
        let filter = filter.context("no attributes")?;
        let mut luid = [0; 8];
        luid[..4].copy_from_slice(&gpu.luid.LowPart.to_ne_bytes());
        luid[4..].copy_from_slice(&gpu.luid.HighPart.to_ne_bytes());
        filter.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)?;

        let h264 = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&h264),
            &filter,
            &mut list,
            &mut count,
        )?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(found)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut name = [0; 256];
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None) } {
        Ok(()) => String::from_utf16_lossy(&name)
            .trim_end_matches('\0')
            .to_owned(),
        Err(_) => "unknown encoder".into(),
    }
}

pub fn read_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut len) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}
