//! Notices when a program copies something.

use anyhow::Result;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSPasteboard;

/// Password managers add this to what they copy (see nspasteboard.org).
const CONCEALED: &str = "org.nspasteboard.ConcealedType";

/// How often something was copied since the Mac was switched on.
pub struct Changes(isize);

impl Changes {
    #[expect(clippy::unnecessary_wraps, reason = "it can fail on Linux")]
    pub fn watch() -> Result<Self> {
        Ok(Self(count()))
    }

    /// Whether anything was copied since the last call.
    pub fn any(&mut self) -> bool {
        let count = count();
        std::mem::replace(&mut self.0, count) != count
    }

    #[expect(clippy::unused_self, reason = "Linux needs it")]
    pub fn is_private(&self) -> bool {
        autoreleasepool(|_| {
            let types = NSPasteboard::generalPasteboard().types();
            types.is_some_and(|types| types.iter().any(|kind| kind.to_string() == CONCEALED))
        })
    }
}

fn count() -> isize {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount())
}
