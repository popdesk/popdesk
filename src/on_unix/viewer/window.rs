//! The picture window itself, which runs as a program of its own.

use std::io::BufReader;
use std::os::unix::ffi::OsStringExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use anyhow::{Context as _, Result};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CustomCursor, Fullscreen, Window, WindowId};

use super::render::{self, ToRender};
use super::wire::{FromWindow, ToWindow};
use crate::area::{fit, to_remote};
use crate::on_unix::keys;
use crate::protocol::{Button, PointerMove, Position, ToHost, ToViewer};

/// One notch of the wheel.
const NOTCH: f64 = 120.;
/// How far a notch moves things on a touchpad, before the screen's zoom.
const PIXELS_PER_NOTCH: f64 = 40.;

enum Order {
    Cursor(ToViewer),
    Title(String),
    Close(Option<String>),
}

/// Runs until the window is closed or the app that started it is gone.
pub fn run() -> Result<()> {
    let result = open();
    if let Err(error) = &result {
        send(&FromWindow::Closed(Some(format!("{error:#}"))));
    }
    result
}

fn open() -> Result<()> {
    let mut builder = EventLoop::<Order>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS as _;
        // Its shortcuts, such as Command+Q, are meant for the other PC.
        builder.with_default_menu(false);
    }
    let event_loop = builder.build().context("couldn't open a window")?;
    let (to_render, for_render) = channel();
    let (orders, to_video) = (event_loop.create_proxy(), to_render.clone());
    std::thread::Builder::new()
        .name("from the app".into())
        .spawn(move || {
            let mut stdin = BufReader::new(std::io::stdin());
            loop {
                let order = match ToWindow::read(&mut stdin) {
                    Ok(ToWindow::Video { data, intact }) => {
                        let _ = to_video.send(ToRender::Video { data, intact });
                        continue;
                    }
                    Ok(ToWindow::Cursor(cursor)) => Order::Cursor(cursor),
                    Ok(ToWindow::Title(title)) => Order::Title(title),
                    Err(_) => Order::Close(None),
                };
                let is_over = matches!(order, Order::Close(_));
                if orders.send_event(order).is_err() || is_over {
                    return;
                }
            }
        })?;
    let mut app = App {
        title: std::env::args().nth(2).unwrap_or_default(),
        proxy: event_loop.create_proxy(),
        to_render,
        for_render: Some(for_render),
        renderer: None,
        window: None,
        picture_size: Arc::default(),
        mouse: PhysicalPosition::default(),
        sequence: 0,
        control: false,
        alt: false,
        scrolled: (0., 0.),
        dropped: Vec::new(),
    };
    event_loop
        .run_app(&mut app)
        .context("the window stopped working")?;
    // The picture has to go before the window it's in.
    let _ = app.to_render.send(ToRender::Close);
    if let Some(renderer) = app.renderer.take() {
        let _ = renderer.join();
    }
    Ok(())
}

fn send(event: &FromWindow) {
    // If the app is gone, the end of its messages closes the window.
    let _ = event.write(&mut std::io::stdout().lock());
}

struct App {
    title: String,
    proxy: EventLoopProxy<Order>,
    to_render: Sender<ToRender>,
    for_render: Option<Receiver<ToRender>>,
    renderer: Option<JoinHandle<()>>,
    window: Option<Arc<Window>>,
    /// Width and height, or 0 before the first picture.
    picture_size: Arc<AtomicU64>,
    mouse: PhysicalPosition<f64>,
    sequence: u32,
    control: bool,
    alt: bool,
    /// Bits of scrolling that are too small to send yet.
    scrolled: (f64, f64),
    /// Files arrive one at a time, even if they were dropped together.
    dropped: Vec<Vec<u8>>,
}

impl App {
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<Arc<Window>> {
        let monitor = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next());
        let room = monitor.map_or(PhysicalSize::new(1280, 800), |m| m.size());
        #[cfg_attr(target_os = "macos", expect(unused_mut))]
        let mut attributes = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(PhysicalSize::new(room.width * 8 / 10, room.height * 8 / 10));
        #[cfg(target_os = "linux")]
        {
            // Lets the desktop find popdesk's icon.
            use winit::platform::{wayland, x11};
            attributes = wayland::WindowAttributesExtWayland::with_name(attributes, "popdesk", "");
            attributes = x11::WindowAttributesExtX11::with_name(attributes, "popdesk", "popdesk");
        }
        let window = event_loop
            .create_window(attributes)
            .context("couldn't open a window")?;
        let window = Arc::new(window);

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY | wgpu::Backends::GL,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: Some(Box::new(event_loop.owned_display_handle())),
        });
        let surface = instance
            .create_surface(window.clone())
            .context("couldn't draw in the window")?;
        let inbox = self.for_render.take().context("opened twice")?;
        let (size, picture_size) = (window.inner_size(), self.picture_size.clone());
        let proxy = self.proxy.clone();
        let renderer = std::thread::Builder::new()
            .name("viewer video".into())
            .spawn(move || {
                let ask = || send(&FromWindow::KeyframeNeeded);
                let size = (size.width, size.height);
                let result = render::run(&instance, surface, size, &inbox, &picture_size, &ask);
                if let Err(error) = result {
                    let _ = proxy.send_event(Order::Close(Some(format!("{error:#}"))));
                }
            })?;
        self.renderer = Some(renderer);
        window.focus_window();
        Ok(window)
    }

    fn close(&self, event_loop: &ActiveEventLoop, reason: Option<String>) {
        send(&FromWindow::Input(ToHost::ReleaseAll));
        send(&FromWindow::Closed(reason));
        event_loop.exit();
    }

    fn position(&self, window: &Window) -> Position {
        let window = window.inner_size().into();
        let packed = self.picture_size.load(Ordering::Relaxed);
        let picture = match ((packed >> 32) as u32, packed as u32) {
            (0, _) => window,
            size => size,
        };
        let (x, y) = self.mouse.into();
        to_remote(fit(picture, window), x, y)
    }

    fn key(&mut self, window: &Window, event: &KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else {
            return;
        };
        let down = event.state == ElementState::Pressed;
        match code {
            KeyCode::ControlLeft | KeyCode::ControlRight => self.control = down,
            KeyCode::AltLeft | KeyCode::AltRight => self.alt = down,
            KeyCode::Enter if self.control && self.alt => {
                if down && !event.repeat {
                    let is_full = window.fullscreen().is_some();
                    window.set_fullscreen((!is_full).then_some(Fullscreen::Borderless(None)));
                }
                return;
            }
            _ => {}
        }
        if let Some((scan_code, extended)) = keys::to_wire(code) {
            send(&FromWindow::Input(ToHost::Key {
                scan_code,
                extended,
                down,
            }));
        }
    }

    fn scroll(&mut self, window: &Window, delta: MouseScrollDelta) {
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
            MouseScrollDelta::PixelDelta(by) => {
                let notch = PIXELS_PER_NOTCH * window.scale_factor();
                (by.x / notch, by.y / notch)
            }
        };
        // Here, positive means that the content moves to the right.
        self.scrolled.0 -= x * NOTCH;
        self.scrolled.1 += y * NOTCH;
        let whole = |left: &mut f64| {
            let whole = left.trunc();
            *left -= whole;
            whole as i16
        };
        let horizontal = whole(&mut self.scrolled.0);
        let vertical = whole(&mut self.scrolled.1);
        if (horizontal, vertical) != (0, 0) {
            send(&FromWindow::Input(ToHost::Wheel {
                horizontal,
                vertical,
            }));
        }
    }

    fn set_cursor(&self, event_loop: &ActiveEventLoop, cursor: ToViewer) {
        let Some(window) = &self.window else {
            return;
        };
        let ToViewer::Cursor {
            width,
            height,
            hotspot_x,
            hotspot_y,
            bgra,
        } = cursor
        else {
            window.set_cursor_visible(!matches!(cursor, ToViewer::CursorHidden));
            return;
        };
        if let Some(rgba) = cursor_pixels((width, height), bgra)
            && let Ok(source) = CustomCursor::from_rgba(rgba, width, height, hotspot_x, hotspot_y)
        {
            window.set_cursor(event_loop.create_custom_cursor(source));
            window.set_cursor_visible(true);
        }
    }
}

/// The other PC isn't trusted, so its numbers have to add up.
fn cursor_pixels((width, height): (u16, u16), mut pixels: Vec<u8>) -> Option<Vec<u8>> {
    let fits = (1..=512).contains(&width) && (1..=512).contains(&height);
    if !fits || pixels.len() != usize::from(width) * usize::from(height) * 4 {
        return None;
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(pixels)
}

impl ApplicationHandler<Order> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        match self.create_window(event_loop) {
            Ok(window) => self.window = Some(window),
            Err(error) => self.close(event_loop, Some(format!("{error:#}"))),
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, order: Order) {
        match order {
            Order::Cursor(cursor) => self.set_cursor(event_loop, cursor),
            Order::Title(title) => {
                if let Some(window) = &self.window {
                    window.set_title(&title);
                }
            }
            Order::Close(reason) => self.close(event_loop, reason),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else {
            return;
        };
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse = position;
                self.sequence = self.sequence.wrapping_add(1);
                send(&FromWindow::Pointer(PointerMove {
                    sequence: self.sequence,
                    to: self.position(&window),
                }));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                    MouseButton::Back => Button::Back,
                    MouseButton::Forward => Button::Forward,
                    MouseButton::Other(_) => return,
                };
                send(&FromWindow::Input(ToHost::Button {
                    button,
                    down: state == ElementState::Pressed,
                    at: self.position(&window),
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => self.scroll(&window, delta),
            // Made up by winit when the window gets or loses the focus.
            WindowEvent::KeyboardInput {
                is_synthetic: true, ..
            } => {}
            WindowEvent::KeyboardInput { event, .. } => self.key(&window, &event),
            WindowEvent::Focused(false) => {
                (self.control, self.alt) = (false, false);
                send(&FromWindow::Input(ToHost::ReleaseAll));
            }
            WindowEvent::DroppedFile(path) => {
                self.dropped.push(path.into_os_string().into_vec());
            }
            WindowEvent::Resized(size) => {
                let _ = self.to_render.send(ToRender::Size(size.width, size.height));
            }
            WindowEvent::RedrawRequested => {
                let _ = self.to_render.send(ToRender::Redraw);
            }
            WindowEvent::CloseRequested => self.close(event_loop, None),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _: &ActiveEventLoop) {
        if !self.dropped.is_empty() {
            send(&FromWindow::Dropped(std::mem::take(&mut self.dropped)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_cursors_but_only_from_sensible_data() {
        assert_eq!(
            cursor_pixels((1, 1), vec![1, 2, 3, 4]),
            Some(vec![3, 2, 1, 4])
        );
        assert_eq!(cursor_pixels((32, 32), vec![255; 100]), None);
        assert_eq!(cursor_pixels((0, 0), Vec::new()), None);
        assert_eq!(cursor_pixels((60000, 60000), Vec::new()), None);
    }
}
