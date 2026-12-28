use anyhow::{Context as _, Result, bail};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use super::convert::{Converter, Direction};
use super::encoder::read_bytes;
use super::gpu::Gpu;
use super::pack;
use super::software::{nv12_to_bgra, sample_from, take_output};

/// Damaged video can also cause a failure, so one isn't proof of broken hardware.
const FAILURES_BEFORE_SOFTWARE: u32 = 3;

/// Turns H.264 back into pictures, on the graphics card if it can.
pub struct Decoder {
    gpu: Gpu,
    codec: Codec,
    picture: Option<Picture>,
    failures: u32,
    wants_keyframe: bool,
    /// Kept between frames, because getting this much memory takes a while.
    pixels: Vec<u8>,
}

/// The newest decoded picture, in screen colours.
struct Picture {
    texture: ID3D11Texture2D,
    size: (u32, u32),
    to_screen: Option<Converter>,
}

impl Decoder {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        let codec = Codec::hardware(gpu).or_else(|_| Codec::software())?;
        Ok(Self::with(gpu, codec))
    }

    fn with(gpu: &Gpu, codec: Codec) -> Self {
        Self {
            gpu: gpu.clone(),
            codec,
            picture: None,
            failures: 0,
            wants_keyframe: false,
            pixels: Vec::new(),
        }
    }

    pub fn is_hardware(&self) -> bool {
        self.codec.hardware
    }

    /// The newest picture and its size.
    pub fn picture(&self) -> Option<(&ID3D11Texture2D, (u32, u32))> {
        self.picture.as_ref().map(|p| (&p.texture, p.size))
    }

    /// True once after a failure: decoding can only resume from a keyframe.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.wants_keyframe)
    }

    /// Decodes one frame. Returns whether `picture` is new.
    pub fn decode(&mut self, data: &[u8]) -> Result<bool> {
        match self.try_decode(data) {
            Ok(true) => {
                self.failures = 0;
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(_) => {
                self.failures += 1;
                self.wants_keyframe = true;
                self.picture = None;
                self.codec = if self.failures < FAILURES_BEFORE_SOFTWARE && self.codec.hardware {
                    Codec::hardware(&self.gpu).or_else(|_| Codec::software())?
                } else {
                    Codec::software()?
                };
                Ok(false)
            }
        }
    }

    fn try_decode(&mut self, data: &[u8]) -> Result<bool> {
        let Some(sample) = self.codec.decode(data)? else {
            return Ok(false);
        };
        let size = self.codec.size;
        if self.picture.as_ref().is_none_or(|p| p.size != size) {
            self.picture = Some(Picture {
                texture: self.gpu.texture(
                    size,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                )?,
                size,
                to_screen: if self.codec.hardware {
                    Some(Converter::new(&self.gpu, Direction::ToScreen, size, size)?)
                } else {
                    None
                },
            });
        }
        let picture = self.picture.as_ref().context("just created")?;

        match &picture.to_screen {
            Some(converter) => unsafe {
                let buffer: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)?
                    .cast()
                    .context("the decoder isn't using the graphics card")?;
                let mut decoded: Option<ID3D11Texture2D> = None;
                buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut decoded).cast())?;
                let decoded = decoded.context("no decoded picture")?;
                converter.convert(&decoded, buffer.GetSubresourceIndex()?, &picture.texture)?;
            },
            None => {
                let nv12 = read_bytes(&sample)?;
                let (stride, lines) = self.codec.padded;
                if nv12.len() < stride * lines * 3 / 2 {
                    bail!("the decoder returned an incomplete picture");
                }
                let visible = (size.0 as usize, size.1 as usize);
                nv12_to_bgra(&nv12, (stride, lines), visible, &mut self.pixels);
                unsafe {
                    self.gpu.context.UpdateSubresource(
                        &picture.texture,
                        0,
                        None,
                        self.pixels.as_ptr().cast(),
                        size.0 * 4,
                        0,
                    );
                }
            }
        }
        Ok(true)
    }
}

/// Windows' H.264 decoder. The same one runs on the graphics card or processor.
struct Codec {
    transform: IMFTransform,
    hardware: bool,
    /// The visible size.
    size: (u32, u32),
    /// Bytes per row and number of rows, including the padding decoders add.
    padded: (usize, usize),
    frames: i64,
}

impl Codec {
    fn hardware(gpu: &Gpu) -> Result<Self> {
        let manager = gpu.manager.as_ref().context("no video hardware")?;
        Self::start(Some(manager))
    }

    fn software() -> Result<Self> {
        Self::start(None)
    }

    fn start(manager: Option<&IMFDXGIDeviceManager>) -> Result<Self> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("this PC has no H.264 decoder")?;
            if let Some(manager) = manager {
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    .context("decoder refused the graphics device")?;
            }
            // Without this, the decoder holds several frames back in case they're out of order.
            transform
                .GetAttributes()?
                .SetUINT32(&CODECAPI_AVLowLatencyMode, 1)?;

            let kind = MFCreateMediaType()?;
            kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            kind.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            // A placeholder. The decoder reads the real size from the stream.
            kind.SetUINT64(&MF_MT_FRAME_SIZE, pack(1920, 1080))?;
            transform.SetInputType(0, &kind, 0)?;

            let mut codec = Self {
                transform,
                hardware: manager.is_some(),
                size: (0, 0),
                padded: (0, 0),
                frames: 0,
            };
            codec.choose_output()?;
            let transform = &codec.transform;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(codec)
        }
    }

    /// Normally returns exactly one picture. If there are more, only the newest
    /// is worth showing.
    fn decode(&mut self, data: &[u8]) -> Result<Option<IMFSample>> {
        let sample = sample_from(data)?;
        unsafe { sample.SetSampleTime(self.frames * 166_667)? };
        self.frames += 1;

        let mut newest = None;
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                newest = self.newest_output()?;
                unsafe { self.transform.ProcessInput(0, &sample, 0)? };
            }
            result => result.context("the video couldn't be decoded")?,
        }
        Ok(self.newest_output()?.or(newest))
    }

    fn newest_output(&mut self) -> Result<Option<IMFSample>> {
        let (mut newest, mut changes) = (None, 0);
        loop {
            match take_output(&self.transform) {
                Ok(Some(sample)) => newest = Some(sample),
                Ok(None) => return Ok(newest),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE && changes < 3 => {
                    changes += 1;
                    self.choose_output()?;
                }
                Err(e) => return Err(e).context("the video couldn't be decoded"),
            }
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        unsafe {
            for index in 0.. {
                let kind = self
                    .transform
                    .GetOutputAvailableType(0, index)
                    .context("the decoder can't output NV12")?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &kind, 0)?;
                let packed = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let full = ((packed >> 32) as u32, packed as u32);
                let stride = kind.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(full.0);
                self.padded = (stride as usize, full.1 as usize);
                self.size = visible_size(&kind).unwrap_or(full);
                break;
            }
            Ok(())
        }
    }
}

/// Reads an `MFVideoArea`: two 4-byte offsets, then the visible width and height.
fn visible_size(kind: &IMFMediaType) -> Option<(u32, u32)> {
    let mut area = [0; 16];
    unsafe { kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) }.ok()?;
    let field =
        |at: usize| u32::from_ne_bytes([area[at], area[at + 1], area[at + 2], area[at + 3]]);
    Some((field(8), field(12)))
}
