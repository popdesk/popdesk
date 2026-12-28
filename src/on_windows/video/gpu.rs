use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, MF_VERSION, MFCreateDXGIDeviceManager, MFSTARTUP_LITE, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::Interface;

/// One graphics card (or its software stand-in), shared by capture, conversion, encoding and decoding.
#[derive(Clone)]
pub struct Gpu {
    pub name: String,
    pub luid: LUID,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// Missing when the card has no video hardware.
    pub manager: Option<IMFDXGIDeviceManager>,
}

/// Call once on every thread that touches video.
pub fn init_thread() -> Result<()> {
    unsafe {
        // Fails harmlessly if the thread was already set up.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE).context("Windows media features are missing")
    }
}

/// Every graphics card, best first. Windows' own software renderer comes last:
/// it's what drives the screen on virtual machines and PCs without a driver.
pub fn adapters() -> Result<Vec<IDXGIAdapter1>> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut found = Vec::new();
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let software = adapter.GetDesc1()?.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
            found.push((software, adapter));
        }
        found.sort_by_key(|(software, _)| *software);
        Ok(found.into_iter().map(|(_, adapter)| adapter).collect())
    }
}

impl Gpu {
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        Self::start(Some(adapter), D3D_DRIVER_TYPE_UNKNOWN)
    }

    /// Draws on the processor. Works on every PC.
    pub fn software() -> Result<Self> {
        Self::start(None, D3D_DRIVER_TYPE_WARP)
    }

    fn start(adapter: Option<&IDXGIAdapter1>, driver: D3D_DRIVER_TYPE) -> Result<Self> {
        let video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        // Cards without video hardware refuse the first set of flags.
        let (device, context) = create_device(adapter, driver, video)
            .or_else(|_| create_device(adapter, driver, D3D11_CREATE_DEVICE_BGRA_SUPPORT))
            .context("couldn't start the graphics card")?;
        unsafe {
            // Media Foundation uses the device from its own threads.
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let dxgi: IDXGIDevice1 = device.cast()?;
            // Don't let the driver queue up frames behind our back.
            dxgi.SetMaximumFrameLatency(1)?;
            let desc = dxgi.GetAdapter()?.GetDesc()?;
            Ok(Self {
                name: String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .to_owned(),
                luid: desc.AdapterLuid,
                manager: video_manager(&device).ok(),
                device,
                context,
            })
        }
    }

    pub fn texture(
        &self,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        bind: D3D11_BIND_FLAG,
    ) -> Result<ID3D11Texture2D> {
        self.create(D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        })
    }

    /// One colour, in the format that the screen is captured in.
    pub fn plain(&self, size: (u32, u32), colour: [f32; 4]) -> Result<ID3D11Texture2D> {
        let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        let texture = self.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
        let mut target = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&texture, None, Some(&mut target))?;
            let target = target.context("no render target")?;
            self.context.ClearRenderTargetView(&target, &colour);
        }
        Ok(texture)
    }

    pub fn create(&self, desc: D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        let mut texture = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        texture.context("no texture")
    }
}

fn create_device(
    adapter: Option<&IDXGIAdapter1>,
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter: Option<IDXGIAdapter> = adapter.map(|a| a.cast()).transpose()?;
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((
        device.context("no graphics device")?,
        context.context("no graphics context")?,
    ))
}

fn video_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    unsafe {
        device.cast::<ID3D11VideoDevice>()?;
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.context("no device manager")?;
        manager.ResetDevice(device, token)?;
        Ok(manager)
    }
}

/// Copies pictures from the graphics card to memory.
pub struct Reader {
    staging: ID3D11Texture2D,
    height: u32,
}

impl Reader {
    pub fn new(gpu: &Gpu, (width, height): (u32, u32)) -> Result<Self> {
        let staging = gpu.create(D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        })?;
        Ok(Self { staging, height })
    }

    /// Calls `use_pixels` with BGRA pixels and the number of bytes per row.
    pub fn read<T>(
        &self,
        gpu: &Gpu,
        picture: &ID3D11Texture2D,
        use_pixels: impl FnOnce(&[u8], usize) -> T,
    ) -> Result<T> {
        unsafe {
            gpu.context.CopyResource(&self.staging, picture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("couldn't read the picture back")?;
            let pitch = mapped.RowPitch as usize;
            let pixels =
                std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * self.height as usize);
            let result = use_pixels(pixels, pitch);
            gpu.context.Unmap(&self.staging, 0);
            Ok(result)
        }
    }
}
