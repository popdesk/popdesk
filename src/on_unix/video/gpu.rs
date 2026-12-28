//! Stands where Windows' graphics card does. Pictures stay in normal memory here.

use anyhow::Result;

use super::capture::Picture;

pub struct Gpu;

impl Gpu {
    /// A picture of one colour, given as red, green, blue and an unused fourth.
    #[expect(clippy::unnecessary_wraps, reason = "it can fail on Windows")]
    pub fn plain(&self, size: (u32, u32), colour: [f32; 4]) -> Result<Picture> {
        let [red, green, blue, _] = colour.map(|part| (part * 255.).round() as u8);
        let colour = [blue, green, red];
        Ok(Picture::Plain { size, colour })
    }
}

#[expect(clippy::unnecessary_wraps, reason = "it can fail on Windows")]
pub fn init_thread() -> Result<()> {
    Ok(())
}
