use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::gpu::{self, Gpu};
use crate::protocol::ToViewer;

/// Copies the main screen as it changes, using Windows' desktop duplication.
pub struct Capture {
    pub gpu: Gpu,
    /// Rounded down to even numbers, because video encoders need that.
    pub size: (u32, u32),
    /// The latest picture of the screen, without the mouse cursor.
    pub picture: ID3D11Texture2D,
    duplication: IDXGIOutputDuplication,
    cursor_visible: bool,
}

#[derive(Default)]
pub struct Update {
    /// `picture` has changed.
    pub picture: bool,
    pub cursor: Option<ToViewer>,
}

/// Windows ended the capture. This is normal when the resolution changes, a
/// full-screen game starts, or an admin prompt appears. Start a new one.
#[derive(Debug, thiserror::Error)]
#[error("screen capture was interrupted")]
pub struct Interrupted;

impl Capture {
    pub fn new() -> Result<Self> {
        let (adapter, output) = main_screen()?;
        let gpu = Gpu::new(&adapter)?;
        let duplication = match unsafe { output.DuplicateOutput(&gpu.device) } {
            Ok(duplication) => duplication,
            // The lock screen and admin prompts are off limits. They end by themselves.
            Err(e) if [E_ACCESSDENIED, DXGI_ERROR_ACCESS_LOST].contains(&e.code()) => {
                return Err(Interrupted.into());
            }
            Err(e) => return Err(e).context("couldn't capture the screen"),
        };
        let mode = unsafe { duplication.GetDesc() }.ModeDesc;
        let size = (mode.Width & !1, mode.Height & !1);
        let picture = gpu.texture(
            size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
        )?;
        Ok(Self {
            gpu,
            size,
            picture,
            duplication,
            cursor_visible: true,
        })
    }

    /// Waits up to `timeout_ms` for something on the screen to change.
    pub fn next(&mut self, timeout_ms: u32) -> Result<Update> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Update::default()),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(Interrupted.into()),
                Err(e) => return Err(e).context("screen capture failed"),
            }
            let update = self.read(&info, resource);
            // Release even after an error, or Windows won't hand out another frame.
            let released = self.duplication.ReleaseFrame();
            let update = update?;
            match released {
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => Err(Interrupted.into()),
                Err(e) => Err(e).context("screen capture failed"),
                Ok(()) => Ok(update),
            }
        }
    }

    unsafe fn read(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> Result<Update> {
        let mut update = Update::default();
        unsafe {
            if info.LastPresentTime != 0 {
                let screen: ID3D11Texture2D = resource.context("no screen picture")?.cast()?;
                let visible = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: self.size.0,
                    bottom: self.size.1,
                    back: 1,
                };
                self.gpu.context.CopySubresourceRegion(
                    &self.picture,
                    0,
                    0,
                    0,
                    0,
                    &screen,
                    0,
                    Some(&visible),
                );
                update.picture = true;
            }

            if info.PointerShapeBufferSize > 0 {
                let mut bytes = vec![0; info.PointerShapeBufferSize as usize];
                let (mut needed, mut shape) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
                self.duplication.GetFramePointerShape(
                    bytes.len() as u32,
                    bytes.as_mut_ptr().cast(),
                    &mut needed,
                    &mut shape,
                )?;
                update.cursor = cursor_message(&shape, &bytes);
            }
            if info.LastMouseUpdateTime != 0 {
                let visible = info.PointerPosition.Visible.as_bool();
                // Windows sends the shape again when the cursor comes back.
                if !visible && self.cursor_visible {
                    update.cursor = Some(ToViewer::CursorHidden);
                }
                self.cursor_visible = visible;
            }
        }
        Ok(update)
    }
}

fn main_screen() -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    for adapter in gpu::adapters()? {
        for index in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(index) }) else {
                break;
            };
            let desc = unsafe { output.GetDesc()? };
            // Windows always puts the main screen's corner at 0, 0.
            let corner = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
            if desc.AttachedToDesktop.as_bool() && corner == (0, 0) {
                return Ok((adapter, output.cast()?));
            }
        }
    }
    bail!("no screen found")
}

/// Turns Windows' three cursor formats into plain BGRA.
fn cursor_message(shape: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, bytes: &[u8]) -> Option<ToViewer> {
    let kind = DXGI_OUTDUPL_POINTER_SHAPE_TYPE(shape.Type as i32);
    let monochrome = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME;
    let width = shape.Width as usize;
    // Monochrome cursors store two masks, one above the other.
    let height = shape.Height as usize / if monochrome { 2 } else { 1 };
    let pitch = shape.Pitch as usize;

    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            if monochrome {
                let bit = |row: usize| -> Option<bool> {
                    Some(bytes.get(row * pitch + x / 8)? >> (7 - x % 8) & 1 == 1)
                };
                bgra.extend(match (bit(y)?, bit(y + height)?) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0, 0, 0, 0],
                    // "Invert the screen" can't be drawn as a normal cursor. Black
                    // is what the text cursor looks like on a white page.
                    (true, true) => [0, 0, 0, 255],
                });
            } else {
                let at = y * pitch + x * 4;
                let pixel: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
                let [b, g, r, a] = pixel;
                bgra.extend(if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR {
                    match (a, [b, g, r]) {
                        (0, _) => [b, g, r, 255],
                        (_, [0, 0, 0]) => [0, 0, 0, 0],
                        _ => [0, 0, 0, 255],
                    }
                } else {
                    pixel
                });
            }
        }
    }
    Some(ToViewer::Cursor {
        width: width as u16,
        height: height as u16,
        hotspot_x: shape.HotSpot.x as u16,
        hotspot_y: shape.HotSpot.y as u16,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(
        kind: DXGI_OUTDUPL_POINTER_SHAPE_TYPE,
        height: u32,
        pitch: u32,
    ) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind.0 as u32,
            Width: 2,
            Height: height,
            Pitch: pitch,
            ..Default::default()
        }
    }

    fn pixels(message: Option<ToViewer>) -> Vec<[u8; 4]> {
        match message {
            Some(ToViewer::Cursor {
                width,
                height,
                bgra,
                ..
            }) => {
                assert_eq!(bgra.len(), width as usize * height as usize * 4);
                bgra.chunks(4).map(|p| p.try_into().unwrap()).collect()
            }
            other => panic!("not a cursor: {other:?}"),
        }
    }

    const CLEAR: [u8; 4] = [0, 0, 0, 0];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    #[test]
    fn converts_monochrome_cursors() {
        // 2x2 pixels: the first two rows are the AND mask, the last two the XOR mask.
        let shape = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, 4, 1);
        let bytes = [0b0000_0000, 0b1100_0000, 0b0100_0000, 0b0100_0000];
        assert_eq!(
            pixels(cursor_message(&shape, &bytes)),
            [BLACK, WHITE, CLEAR, BLACK]
        );
    }

    #[test]
    fn converts_color_cursors_with_padding() {
        let bytes = [
            1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 9, 9, 9, 8, 8, 8, 8, 0, 0, 0, 0,
        ];
        let color = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, 2, 12);
        assert_eq!(
            pixels(cursor_message(&color, &bytes)),
            [[1, 2, 3, 4], [5, 6, 7, 8], [9; 4], [8; 4]]
        );
        let bytes = [1, 2, 3, 0, 0, 0, 0, 255];
        let masked = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, 1, 8);
        assert_eq!(
            pixels(cursor_message(&masked, &bytes)),
            [[1, 2, 3, 255], CLEAR]
        );
    }

    #[test]
    fn ignores_cursors_with_missing_data() {
        let shape = shape(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, 2, 8);
        assert_eq!(cursor_message(&shape, &[0; 10]), None);
    }
}
