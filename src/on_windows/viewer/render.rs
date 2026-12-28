//! Decodes video and puts it on the screen, skipping every queue it can.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{BOOL, Interface, PCSTR, s};

use crate::area::fit;
use crate::h264::Gaps;
use crate::video::decoder::Decoder;
use crate::video::gpu::{self, Gpu};

pub enum ToRender {
    Video {
        data: Arc<[u8]>,
        intact: bool,
    },
    /// The window changed size or was uncovered.
    Redraw,
    Close,
}

/// Runs until the window closes. `picture_size` tells the window how to map the mouse.
pub fn run(
    window: HWND,
    inbox: &Receiver<ToRender>,
    picture_size: &AtomicU64,
    ask_for_keyframe: &dyn Fn(),
) -> Result<()> {
    gpu::init_thread()?;
    let gpu = best_gpu()?;
    let mut decoder = Decoder::new(&gpu)?;
    let mut screen = Screen::new(&gpu, window)?;
    let mut gaps = Gaps::default();

    loop {
        let Ok(first) = inbox.recv() else {
            return Ok(());
        };
        let mut next = Some(first);
        // Decode everything that has arrived, but only show the newest.
        while let Some(message) = next {
            match message {
                ToRender::Close => return Ok(()),
                ToRender::Redraw => {}
                ToRender::Video { data, intact } => {
                    if gaps.may_decode(&data, intact, ask_for_keyframe) {
                        decoder.decode(&data)?;
                        if decoder.take_keyframe_request() {
                            gaps.failed(ask_for_keyframe);
                        }
                    }
                }
            }
            next = inbox.try_recv().ok();
        }
        if let Some((picture, size)) = decoder.picture() {
            picture_size.store(
                u64::from(size.0) << 32 | u64::from(size.1),
                Ordering::Relaxed,
            );
            screen.show(picture, size)?;
        }
    }
}

/// The first graphics card that works, or Windows' software renderer.
fn best_gpu() -> Result<Gpu> {
    for adapter in gpu::adapters()? {
        if let Ok(gpu) = Gpu::new(&adapter) {
            return Ok(gpu);
        }
    }
    Gpu::software()
}

const SHADERS: &str = "
struct Corner { float4 position : SV_Position; float2 at : TEXCOORD; };

// One triangle that covers the whole picture, so there's no seam down the middle.
Corner corner(uint id : SV_VertexID) {
    Corner c;
    c.at = float2((id << 1) & 2, id & 2);
    c.position = float4(c.at * float2(2, -2) + float2(-1, 1), 0, 1);
    return c;
}

Texture2D picture : register(t0);
SamplerState smoothing : register(s0);

float4 pixel(Corner c) : SV_Target {
    return float4(picture.Sample(smoothing, c.at).rgb, 1);
}";

struct Screen {
    gpu: Gpu,
    window: HWND,
    chain: IDXGISwapChain1,
    /// Lets a frame appear mid-refresh instead of waiting for the next one.
    tearing: bool,
    size: (u32, u32),
    corner: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    smoothing: ID3D11SamplerState,
}

impl Screen {
    fn new(gpu: &Gpu, window: HWND) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory5 = gpu
                .device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetParent()?;
            let mut allowed = BOOL(0);
            let tearing = factory
                .CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&raw mut allowed).cast(),
                    size_of::<BOOL>() as u32,
                )
                .is_ok()
                && allowed.as_bool();
            let size = client_size(window);
            let chain = factory.CreateSwapChainForHwnd(
                &gpu.device,
                window,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.0,
                    Height: size.1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_NONE,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: chain_flags(tearing).0 as u32,
                    ..Default::default()
                },
                None,
                None,
            )?;
            // We handle full screen ourselves.
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;

            let (mut corner, mut pixel, mut smoothing) = (None, None, None);
            let code = compile(s!("corner"), s!("vs_4_0"))?;
            gpu.device
                .CreateVertexShader(bytes(&code), None, Some(&mut corner))?;
            let code = compile(s!("pixel"), s!("ps_4_0"))?;
            gpu.device
                .CreatePixelShader(bytes(&code), None, Some(&mut pixel))?;
            gpu.device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    ..Default::default()
                },
                Some(&mut smoothing),
            )?;
            Ok(Self {
                gpu: gpu.clone(),
                window,
                chain,
                tearing,
                size,
                corner: corner.context("no shader")?,
                pixel: pixel.context("no shader")?,
                smoothing: smoothing.context("no sampler")?,
            })
        }
    }

    fn show(&mut self, picture: &ID3D11Texture2D, picture_size: (u32, u32)) -> Result<()> {
        let size = client_size(self.window);
        unsafe {
            if size != self.size {
                self.size = size;
                self.chain.ResizeBuffers(
                    0,
                    size.0,
                    size.1,
                    DXGI_FORMAT_UNKNOWN,
                    chain_flags(self.tearing),
                )?;
            }
            let device = &self.gpu.device;
            let context = &self.gpu.context;
            let back: ID3D11Texture2D = self.chain.GetBuffer(0)?;
            let (mut target, mut source) = (None, None);
            device.CreateRenderTargetView(&back, None, Some(&mut target))?;
            device.CreateShaderResourceView(picture, None, Some(&mut source))?;
            let target = target.context("no render target")?;

            let area = fit(picture_size, size);
            context.ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
            context.OMSetRenderTargets(Some(&[Some(target)]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: area.x as f32,
                TopLeftY: area.y as f32,
                Width: area.width as f32,
                Height: area.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.corner, None);
            context.PSSetShader(&self.pixel, None);
            context.PSSetShaderResources(0, Some(&[source]));
            context.PSSetSamplers(0, Some(&[Some(self.smoothing.clone())]));
            context.Draw(3, 0);
            // The decoder writes to this picture next, so let go of it.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);

            let flags = if self.tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            self.chain
                .Present(0, flags)
                .ok()
                .context("couldn't update the window")
        }
    }
}

fn chain_flags(tearing: bool) -> DXGI_SWAP_CHAIN_FLAG {
    if tearing {
        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
    } else {
        DXGI_SWAP_CHAIN_FLAG(0)
    }
}

fn client_size(window: HWND) -> (u32, u32) {
    let mut area = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut area) };
    // A minimised window has no size, but a swap chain needs one.
    (area.right.max(1) as u32, area.bottom.max(1) as u32)
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    let result = unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let details = errors.map_or(String::new(), |e| {
        String::from_utf8_lossy(bytes(&e)).into_owned()
    });
    result.with_context(|| format!("shader error: {details}"))?;
    code.context("no shader code")
}

fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shaders_compile() {
        compile(s!("corner"), s!("vs_4_0")).unwrap();
        compile(s!("pixel"), s!("ps_4_0")).unwrap();
    }
}
