use std::mem::ManuallyDrop;

use anyhow::{Context as _, Result};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::gpu::Gpu;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Screen colours to the format video encoders use.
    ToVideo,
    /// Decoded video back to screen colours.
    ToScreen,
}

/// Converts colours and scales, using the graphics card's fixed video hardware.
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Converter {
    pub fn new(gpu: &Gpu, direction: Direction, from: (u32, u32), to: (u32, u32)) -> Result<Self> {
        unsafe {
            let device: ID3D11VideoDevice = gpu.device.cast()?;
            let context: ID3D11VideoContext1 = gpu.context.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            };
            let enumerator =
                device.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: from.0,
                    InputHeight: from.1,
                    OutputFrameRate: rate,
                    OutputWidth: to.0,
                    OutputHeight: to.1,
                    Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                })?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;

            let screen = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            let video = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
            let (input, output) = match direction {
                Direction::ToVideo => (screen, video),
                Direction::ToScreen => (video, screen),
            };
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, input);
            context.VideoProcessorSetOutputColorSpace1(&processor, output);
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Drivers may "enhance" video by default, which blurs text and adds delay.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Decoded frames are padded to a multiple of 16. Leave the padding out.
            let visible = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: from.0 as i32,
                bottom: from.1 as i32,
            };
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&visible));

            Ok(Self {
                device,
                context,
                enumerator,
                processor,
            })
        }
    }

    /// `slice` picks a frame inside `input`, because decoders share one big texture.
    pub fn convert(
        &self,
        input: &ID3D11Texture2D,
        slice: u32,
        output: &ID3D11Texture2D,
    ) -> Result<()> {
        unsafe {
            let mut source = None;
            self.device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: slice,
                        },
                    },
                },
                Some(&mut source),
            )?;
            let mut target = None;
            self.device.CreateVideoProcessorOutputView(
                output,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                },
                Some(&mut target),
            )?;
            let target = target.context("no output view")?;

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(source),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &target,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("colour conversion failed")
        }
    }
}
