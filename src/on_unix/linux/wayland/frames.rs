//! Receives the pictures of the screen from PipeWire, which carries them between programs.

use std::io::Cursor;
use std::mem::size_of;
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use pipewire::context::ContextBox;
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::properties;
use pipewire::spa::buffer::meta::{MetaCursor, MetaVideoDamage};
use pipewire::spa::buffer::{ChunkFlags, DataType};
use pipewire::spa::param::ParamType;
use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pipewire::spa::param::video::{VideoFormat, VideoInfoRaw};
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{ChoiceValue, Object, Pod, Property, Value, object, property};
use pipewire::spa::sys;
use pipewire::spa::utils::{
    Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes,
};
use pipewire::stream::{StreamBox, StreamFlags, StreamState};

use crate::host::Refused;
use crate::on_unix::video::capture::{Interrupted, Update, cursor_message};
use crate::on_unix::video::{I420, bgra_to_i420};
use crate::protocol::ToViewer;

const FIRST_PICTURE_WITHIN: Duration = Duration::from_secs(5);
/// Larger mouse cursors are left out.
const LARGEST_CURSOR: u32 = 256;
/// Changes come as a list of areas. With more than this, it's one large area.
const AREAS: usize = 16;

/// The newest picture. PipeWire's thread writes it and the host reads it.
#[derive(Default)]
pub struct Frames {
    state: Mutex<State>,
    news: Condvar,
}

#[derive(Default)]
struct State {
    size: (usize, usize),
    /// The size of the very first picture.
    first: (usize, usize),
    /// Blue, green, red and an unused one, without gaps between the rows.
    pixels: Vec<u8>,
    /// The rows that are new since the last `copy_to`.
    fresh: Option<Range<usize>>,
    /// The host hasn't heard about the newest picture.
    is_new: bool,
    /// What the mouse cursor looks like, even while it's hidden.
    cursor: Option<ToViewer>,
    is_cursor_shown: bool,
    is_cursor_new: bool,
    ended: Option<String>,
}

impl Frames {
    /// Waits for the first picture. The next `next` then reports everything as new.
    pub fn start_over(&self) -> Result<(usize, usize)> {
        let state = self.state.lock().unwrap();
        let (mut state, _) = self
            .news
            .wait_timeout_while(state, FIRST_PICTURE_WITHIN, |state| {
                state.pixels.is_empty() && state.ended.is_none()
            })
            .unwrap();
        state.check()?;
        if state.pixels.is_empty() {
            bail!("this desktop sends no picture");
        }
        state.fresh = Some(0..state.size.1);
        state.is_new = true;
        state.is_cursor_new = true;
        Ok(state.size)
    }

    pub fn next(&self, size: (usize, usize), timeout: Duration) -> Result<Update> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            state.check()?;
            if state.size != size {
                return Err(Interrupted.into());
            }
            let update = Update {
                picture: std::mem::take(&mut state.is_new),
                cursor: std::mem::take(&mut state.is_cursor_new).then(|| state.shown_cursor()),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if update.picture || update.cursor.is_some() || left.is_zero() {
                return Ok(update);
            }
            state = self.news.wait_timeout(state, left).unwrap().0;
        }
    }

    /// The sizes of the newest and of the very first picture.
    pub fn sizes(&self) -> ((usize, usize), (usize, usize)) {
        let state = self.state.lock().unwrap();
        (state.size, state.first)
    }

    pub fn end(&self, reason: &str) {
        let mut state = self.state.lock().unwrap();
        state.ended.get_or_insert_with(|| reason.into());
        self.news.notify_all();
    }

    pub fn have_ended(&self) -> bool {
        self.state.lock().unwrap().ended.is_some()
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock().unwrap());
        self.news.notify_all();
    }
}

impl State {
    fn check(&self) -> Result<()> {
        match &self.ended {
            Some(reason) => Err(Refused(reason.clone()).into()),
            None => Ok(()),
        }
    }

    fn shown_cursor(&self) -> ToViewer {
        match &self.cursor {
            Some(cursor) if self.is_cursor_shown => cursor.clone(),
            _ => ToViewer::CursorHidden,
        }
    }

    /// Copies these rows of a whole picture, or all of them if its size is new.
    fn take(&mut self, picture: &Whole, rows: Range<usize>) {
        let (width, height) = picture.size;
        let row = width * 4;
        let mut rows = rows.start.min(height)..rows.end.min(height);
        if self.size != picture.size {
            self.size = picture.size;
            self.pixels.clear();
            self.pixels.resize(row * height, 0);
            rows = 0..height;
        }
        if self.first == (0, 0) {
            self.first = picture.size;
        }
        if rows.is_empty() {
            return;
        }
        let target = self.pixels.chunks_exact_mut(row).skip(rows.start);
        let source = picture.bytes.chunks(picture.pitch).skip(rows.start);
        for (target, source) in target.zip(source).take(rows.len()) {
            target.copy_from_slice(&source[..row]);
            if picture.is_red_first {
                for pixel in target.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
        }
        self.fresh = Some(match self.fresh.take() {
            Some(before) => before.start.min(rows.start)..before.end.max(rows.end),
            None => rows,
        });
        self.is_new = true;
    }
}

/// A picture as it arrives.
struct Whole<'a> {
    bytes: &'a [u8],
    size: (usize, usize),
    /// Bytes from one row to the next.
    pitch: usize,
    is_red_first: bool,
}

impl Whole<'_> {
    fn fits(&self) -> bool {
        let row = self.size.0 * 4;
        row > 0
            && self.size.1 > 0
            && self.pitch >= row
            && self.bytes.len() >= self.pitch * (self.size.1 - 1) + row
    }
}

pub struct Pixels(Arc<Frames>);

impl Pixels {
    pub fn of(frames: &Arc<Frames>) -> Self {
        Self(frames.clone())
    }

    pub fn copy_to(&self, target: &mut I420, everything: bool) -> f64 {
        let mut state = self.0.state.lock().unwrap();
        let (width, height) = (state.size.0 & !1, state.size.1 & !1);
        let rows = match state.fresh.take() {
            _ if everything => 0..height,
            // Colours are shared between two rows.
            Some(rows) => rows.start & !1..rows.end.next_multiple_of(2).min(height),
            None => return 0.,
        };
        if rows.is_empty() {
            return 0.;
        }
        let part = rows.len() as f64 / height as f64;
        let pitch = state.size.0 * 4;
        bgra_to_i420(&state.pixels, pitch, (width, height), rows, target);
        part
    }

    #[cfg(test)]
    pub fn to_vec(&self) -> (Vec<u8>, (usize, usize)) {
        let state = self.0.state.lock().unwrap();
        (state.pixels.clone(), state.size)
    }
}

struct Stop;

/// Keeps the pictures coming for as long as it lives.
pub struct Stream(pipewire::channel::Sender<Stop>);

impl Stream {
    pub fn start(pipewire: OwnedFd, node: u32, frames: Arc<Frames>) -> Result<Self> {
        let (stop, stopped) = pipewire::channel::channel();
        std::thread::Builder::new()
            .name("pictures".into())
            .spawn(move || {
                let reason = match receive(pipewire, node, &frames, stopped) {
                    Ok(()) => "this desktop stopped sending it".into(),
                    Err(error) => format!("the picture doesn't arrive: {error:#}"),
                };
                frames.end(&reason);
            })?;
        Ok(Self(stop))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.0.send(Stop);
    }
}

fn receive(
    pipewire: OwnedFd,
    node: u32,
    frames: &Arc<Frames>,
    stopped: pipewire::channel::Receiver<Stop>,
) -> Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None)?;
    let context = ContextBox::new(main_loop.loop_(), None)?;
    let core = context
        .connect_fd(pipewire, None)
        .context("PipeWire doesn't answer")?;
    let about = properties! {
        *pipewire::keys::MEDIA_TYPE => "Video",
        *pipewire::keys::MEDIA_CATEGORY => "Capture",
        *pipewire::keys::MEDIA_ROLE => "Screen",
    };
    let stream = StreamBox::new(&core, "popdesk", about)?;
    let (ends, stops) = (main_loop.clone(), main_loop.clone());
    let _stopped = stopped.attach(main_loop.loop_(), move |Stop| stops.quit());
    let failed = frames.clone();
    let _listener = stream
        .add_local_listener_with_user_data((frames.clone(), VideoInfoRaw::new()))
        .state_changed(move |_, _, _, new| match new {
            StreamState::Error(error) => {
                failed.end(&error);
                ends.quit();
            }
            // The monitor was unplugged, for example.
            StreamState::Unconnected => ends.quit(),
            _ => {}
        })
        .param_changed(|stream, (_, format), id, param| {
            let Some(param) = param.filter(|_| id == ParamType::Format.as_raw()) else {
                return;
            };
            if format.parse(param).is_err() {
                return;
            }
            let wishes = wishes();
            let mut wishes: Vec<&Pod> = wishes.iter().filter_map(|w| Pod::from_bytes(w)).collect();
            let _ = stream.update_params(&mut wishes);
        })
        .process(|stream, (frames, format)| {
            // Each one only says what's new since the one before, so none is left out.
            while let Some(mut buffer) = stream.dequeue_buffer() {
                note(&mut buffer, format, frames);
            }
        })
        .register()?;
    let formats = bytes(formats());
    let mut formats = [Pod::from_bytes(&formats).context("no formats")?];
    stream.connect(
        Direction::Input,
        Some(node),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut formats,
    )?;
    main_loop.run();
    Ok(())
}

fn note(buffer: &mut pipewire::buffer::Buffer, format: &VideoInfoRaw, frames: &Frames) {
    let size = format.size();
    let size = (size.width as usize, size.height as usize);
    let changed = buffer
        .find_meta::<MetaVideoDamage>()
        .and_then(|areas| rows(areas, size.1));
    let cursor = buffer.find_meta::<MetaCursor>().map(read_cursor);
    let picture = buffer.datas_mut().first_mut().and_then(|data| {
        let chunk = data.chunk();
        // Nothing but the mouse has moved then.
        let has_none = chunk.size() == 0 || chunk.flags().contains(ChunkFlags::CORRUPTED);
        let (offset, pitch) = (chunk.offset() as usize, chunk.stride());
        if has_none || !matches!(data.type_(), DataType::MemFd | DataType::MemPtr) {
            return None;
        }
        let picture = Whole {
            bytes: data.data()?.get(offset..)?,
            size,
            pitch: usize::try_from(pitch).ok()?,
            is_red_first: matches!(format.format(), VideoFormat::RGBx | VideoFormat::RGBA),
        };
        picture.fits().then_some(picture)
    });
    if picture.is_none() && cursor.is_none() {
        return;
    }
    frames.change(|state| {
        if let Some(picture) = picture {
            state.take(&picture, changed.unwrap_or(0..size.1));
        }
        if let Some((is_shown, look)) = cursor {
            state.is_cursor_new |= look.is_some() || is_shown != state.is_cursor_shown;
            state.is_cursor_shown = is_shown;
            if look.is_some() {
                state.cursor = look;
            }
        }
    });
}

/// The rows that changed, or `None` if the desktop doesn't say.
fn rows(areas: &MetaVideoDamage, height: usize) -> Option<Range<usize>> {
    areas
        .iter()
        .take(AREAS)
        .map(|area| {
            let top = area.position().y.max(0) as usize;
            let bottom = i64::from(area.position().y) + i64::from(area.size().height);
            top.min(height)..(bottom.max(0) as usize).min(height)
        })
        .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
}

/// Whether the cursor is on this screen, and its look if that's new.
fn read_cursor(cursor: &MetaCursor) -> (bool, Option<ToViewer>) {
    let look = cursor.bitmap().and_then(|bitmap| {
        let size = bitmap.size();
        if size.width == 0 || size.height == 0 {
            // Programs hide the cursor by showing an empty one.
            return Some(ToViewer::CursorHidden);
        }
        if size.width.max(size.height) > LARGEST_CURSOR {
            return None;
        }
        let is_red_first = match bitmap.format() {
            VideoFormat::RGBA => true,
            VideoFormat::BGRA => false,
            _ => return None,
        };
        let row = size.width as usize * 4;
        let pitch = usize::try_from(bitmap.stride())
            .ok()
            .filter(|p| *p >= row)?;
        let mut pixels: Vec<u8> = bitmap
            .bitmap_data()?
            .chunks_exact(pitch)
            .flat_map(|line| &line[..row])
            .copied()
            .collect();
        if is_red_first {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        let hotspot = cursor.hotspot();
        let within = |at: i32, length: u32| at.clamp(0, length as i32 - 1) as u16;
        Some(cursor_message(
            (size.width as u16, size.height as u16),
            (
                within(hotspot.x, size.width),
                within(hotspot.y, size.height),
            ),
            pixels,
        ))
    });
    (cursor.id() != 0, look)
}

/// The kinds of pictures that popdesk understands.
fn formats() -> Object {
    let limit = |width, height| Rectangle { width, height };
    let per_second = |num| Fraction { num, denom: 1 };
    object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            limit(1920, 1080),
            limit(1, 1),
            limit(16384, 16384)
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            per_second(60),
            per_second(0),
            per_second(1000)
        ),
    )
}

/// How pictures should arrive: in plain memory, with a note of what has changed, and
/// with the mouse cursor next to them.
fn wishes() -> [Vec<u8>; 3] {
    let kinds = 1 << DataType::MemFd.as_raw() | 1 << DataType::MemPtr.as_raw();
    let memory = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: kinds,
                    flags: vec![kinds],
                },
            ))),
        )],
    };
    let extra = |kind: u32, default: usize, min: usize, max: usize| Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(sys::SPA_PARAM_META_type, Value::Id(Id(kind))),
            Property::new(
                sys::SPA_PARAM_META_size,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: default as i32,
                        min: min as i32,
                        max: max as i32,
                    },
                ))),
            ),
        ],
    };
    let area = size_of::<sys::spa_meta_region>();
    let cursor = |side: u32| {
        size_of::<sys::spa_meta_cursor>()
            + size_of::<sys::spa_meta_bitmap>()
            + (side * side * 4) as usize
    };
    [
        bytes(memory),
        bytes(extra(
            sys::SPA_META_VideoDamage,
            area * AREAS,
            area,
            area * AREAS,
        )),
        bytes(extra(
            sys::SPA_META_Cursor,
            cursor(64),
            cursor(1),
            cursor(1024),
        )),
    ]
}

fn bytes(object: Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map(|(cursor, _)| cursor.into_inner())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (usize, usize) = (2, 4);

    fn whole(bytes: &[u8]) -> Whole<'_> {
        Whole {
            bytes,
            size: SIZE,
            pitch: 12,
            is_red_first: false,
        }
    }

    #[test]
    fn keeps_what_did_not_change() {
        let frames = Frames::default();
        let (old, new) = ([1; 48], [2; 48]);
        frames.change(|state| state.take(&whole(&old), 1..2));
        assert_eq!(frames.start_over().unwrap(), SIZE);
        let update = frames.next(SIZE, Duration::ZERO).unwrap();
        assert!(update.picture && update.cursor.is_some());
        assert!(!frames.next(SIZE, Duration::ZERO).unwrap().picture);

        frames.change(|state| state.take(&whole(&new), 2..3));
        assert!(frames.next(SIZE, Duration::ZERO).unwrap().picture);
        let state = frames.state.lock().unwrap();
        let rows: Vec<u8> = state.pixels.chunks(8).map(|row| row[0]).collect();
        assert_eq!(rows, [1, 1, 2, 1]);
    }

    #[test]
    fn red_and_blue_change_places() {
        let mut state = State::default();
        let bytes = [10, 20, 30, 0].repeat(12);
        let picture = Whole {
            is_red_first: true,
            ..whole(&bytes)
        };
        state.take(&picture, 0..4);
        assert_eq!(state.pixels[..4], [30, 20, 10, 0]);
    }

    #[test]
    fn a_new_size_starts_over_and_the_end_is_final() {
        let frames = Frames::default();
        let bytes = [0; 48];
        frames.change(|state| state.take(&whole(&bytes), 0..4));
        let error = frames.next((4, 4), Duration::ZERO).err().unwrap();
        assert!(error.is::<Interrupted>());
        frames.end("over");
        frames.end("something else");
        let error = frames.next(SIZE, Duration::ZERO).err().unwrap();
        assert_eq!(error.to_string(), "over");
        assert!(error.is::<Refused>() && frames.start_over().is_err());
    }

    #[test]
    fn pictures_that_are_too_small_are_refused() {
        assert!(whole(&[0; 44]).fits());
        assert!(!whole(&[0; 43]).fits());
        let narrow = Whole {
            pitch: 7,
            ..whole(&[0; 48])
        };
        assert!(!narrow.fits());
    }
}
