//! The main window: your own ID and code, and a form to reach another PC.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClipboardItem, Context, Decorations, Div, Entity, ExternalPaths, FocusHandle,
    FontWeight, Image, ImageFormat, KeyDownEvent, MouseButton, PathPromptOptions, Rgba,
    SharedString, Stateful, TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowKind,
    WindowOptions, div, img, linear_color_stop, linear_gradient, point, prelude::*, px, relative,
    rgb, size,
};

use crate::core::{Activity, Core, Status, address};
use crate::files::{self, Stage, Transfer};
use crate::folders::{downloads_folder, settings_folder};
use crate::guard;
use crate::identity::{is_valid_id, spaced};
use crate::password;
use crate::server::Server;

pub const TITLE: &str = "popdesk";
const MAX_ADDRESS: usize = 100;
const MAX_USERNAME: usize = 30;
/// A username with its key, such as "robin-k7f2-9xqd".
const MAX_TARGET: usize = MAX_USERNAME + 10;
const TOO_QUICK: Duration = Duration::from_millis(800);
/// Time to read the warning before letting in a PC for the first time.
const READ_FIRST: Duration = Duration::from_secs(5);

/// A color in the light theme and in the dark one. They're the website's, and like
/// there, blue means this PC and orange the other one.
#[derive(Clone, Copy)]
struct Tone(u32, u32);

const PAGE: Tone = Tone(0xf6f7f9, 0x0d0f12);
const CARD: Tone = Tone(0xffffff, 0x181b21);
const FIELD: Tone = Tone(0xffffff, 0x0d0f12);
const LINE: Tone = Tone(0xe1e4ea, 0x272b33);
const FIELD_LINE: Tone = Tone(0x8d94a1, 0x4a5160);
const INK: Tone = Tone(0x16181d, 0xf2f4f8);
const SOFT: Tone = Tone(0x5a6170, 0xa3abba);
const PRESS: Tone = Tone(0xf1f3f6, 0x22262e);
const BLUE: Tone = Tone(0x1f5eff, 0x1f5eff);
const BLUE_TOP: Tone = Tone(0x3570ff, 0x3570ff);
const BLUE_DEEP: Tone = Tone(0x1748cf, 0x1748cf);
const BLUE_INK: Tone = Tone(0x1a52e0, 0x8fb0ff);
const ORANGE: Tone = Tone(0xc2410c, 0xc2410c);
const ORANGE_INK: Tone = Tone(0xb63c0a, 0xff9f70);
const AMBER: Tone = Tone(0xf5b84b, 0xf5b84b);
const ON_AMBER: Tone = Tone(0x15171c, 0x15171c);
const WHITE: Tone = Tone(0xffffff, 0xffffff);
const GREEN: Tone = Tone(0x1a9b5f, 0x3ecf8e);

const TEXT_FONT: &str = "Inter";
/// For headings, numbers and buttons.
const DISPLAY_FONT: &str = "Geist";
const LOGO: &[u8] = include_bytes!("../assets/logo.png");

/// All windows follow the theme that's chosen in Windows.
static IS_DARK: AtomicBool = AtomicBool::new(true);

fn follow_theme(window: &Window) {
    let is_light = matches!(
        window.appearance(),
        WindowAppearance::Light | WindowAppearance::VibrantLight
    );
    // To look at the other theme without changing Windows.
    #[cfg(debug_assertions)]
    let is_light = is_light != std::env::var_os("POPDESK_OTHER_THEME").is_some();
    IS_DARK.store(!is_light, Ordering::Relaxed);
}

/// `quietly` leaves the window in the taskbar, for when Windows starts popdesk.
pub fn run(quietly: bool) {
    gpui_platform::application().run(move |cx: &mut App| {
        let fonts: [&[u8]; 2] = [
            include_bytes!("../assets/fonts/Inter.ttf"),
            include_bytes!("../assets/fonts/Geist.ttf"),
        ];
        // Without them, Windows picks its own font.
        let _ = cx
            .text_system()
            .add_fonts(fonts.map(Cow::Borrowed).to_vec());
        let (sender, statuses) = async_channel::unbounded();
        let downloads = downloads_folder();
        let core = Core::start(settings_folder(), downloads, true, move |status| {
            let _ = sender.try_send(status);
        });
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(400.), px(660.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(TITLE.into()),
                ..Default::default()
            }),
            is_resizable: false,
            focus: !quietly,
            // Lets a Linux desktop find the icon.
            app_id: Some(TITLE.into()),
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            let closing = core.clone();
            window.on_window_should_close(cx, move |_, cx| {
                closing.shutdown();
                cx.quit();
                true
            });
            cx.new(|cx| MainWindow::new(core, statuses, window, cx))
        });
        cx.spawn(async move |cx| match opened.await {
            #[cfg(windows)]
            Ok(_) if quietly => crate::install::minimize_own_window(),
            #[cfg(windows)]
            Ok(_) => {}
            #[cfg(not(windows))]
            Ok(window) => {
                if quietly {
                    let _ = window.update(cx, |_, window, _| window.minimize_window());
                }
                let (sender, opened) = async_channel::unbounded();
                crate::install::when_opened_again(move || {
                    let _ = sender.try_send(());
                });
                while opened.recv().await.is_ok() {
                    let _ = window.update(cx, |_, window, cx| {
                        window.activate_window();
                        cx.activate(true);
                    });
                }
            }
            Err(error) => {
                crate::dialog::show_error(&format!("popdesk couldn't open its window: {error:#}"));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        if !quietly {
            cx.activate(true);
        }
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    /// The ID or username to call.
    Target,
    /// The one-time code, or the permanent password.
    Code,
    /// The server of the PC to call.
    Server,
    // In the settings:
    Username,
    OwnServer,
    ServerKey,
    Password,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A one-time code, which anyone may see, or a password, which nobody may.
    Code,
    /// An ID, or a username with its key.
    Target,
    Username,
    Address,
    Secret,
}

/// A box to type in. It only takes what makes sense there.
struct Field {
    text: String,
    kind: Kind,
    length: usize,
    focus: FocusHandle,
}

impl Field {
    fn new(kind: Kind, length: usize, cx: &App) -> Self {
        Self {
            text: String::new(),
            kind,
            length,
            focus: cx.focus_handle(),
        }
    }

    /// Ignores spaces, so a copied "123 456 789" just works.
    fn add(&mut self, text: &str) {
        let fits = |c: &char| match self.kind {
            Kind::Target => c.is_ascii_alphanumeric() || "._-".contains(*c),
            Kind::Username => c.is_ascii_alphanumeric() || "._".contains(*c),
            Kind::Address => c.is_ascii_alphanumeric() || ".-:/".contains(*c),
            Kind::Code | Kind::Secret => c.is_ascii_graphic(),
        };
        let room = self.length - self.text.len();
        let typed: String = text.chars().filter(fits).take(room).collect();
        if matches!(self.kind, Kind::Code | Kind::Secret) {
            self.text.push_str(&typed);
        } else {
            self.text.push_str(&typed.to_ascii_lowercase());
        }
    }

    fn is_number(&self) -> bool {
        self.text.bytes().all(|b| b.is_ascii_digit())
    }

    fn shown(&self) -> String {
        match self.kind {
            Kind::Target if self.is_number() => in_threes(&self.text),
            Kind::Code if self.is_number() && self.text.len() <= 6 => in_threes(&self.text),
            Kind::Code | Kind::Secret => "•".repeat(self.text.len()),
            _ => self.text.clone(),
        }
    }
}

struct MainWindow {
    core: Core,
    logo: Arc<Image>,
    status: Option<Status>,
    target: Field,
    code: Field,
    server: Field,
    username: Field,
    own_server: Field,
    server_key: Field,
    password: Field,
    in_settings: bool,
    /// Which button just copied something.
    copied: Option<&'static str>,
    /// When the prompt appeared.
    asked: Option<Instant>,
    /// When the question about files appeared.
    asked_files: Option<Instant>,
}

impl MainWindow {
    fn new(
        core: Core,
        statuses: async_channel::Receiver<Status>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(status) = statuses.recv().await {
                let shown = this.update_in(cx, |this, window, cx| this.show(status, window, cx));
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
        let target = Field::new(Kind::Target, MAX_TARGET, cx);
        target.focus.focus(window, cx);
        Self {
            core,
            logo: Arc::new(Image::from_bytes(ImageFormat::Png, LOGO.to_vec())),
            status: None,
            target,
            code: Field::new(Kind::Code, password::MAX_LENGTH, cx),
            server: Field::new(Kind::Address, MAX_ADDRESS, cx),
            username: Field::new(Kind::Username, MAX_USERNAME, cx),
            own_server: Field::new(Kind::Address, MAX_ADDRESS, cx),
            server_key: Field::new(Kind::Secret, MAX_ADDRESS, cx),
            password: Field::new(Kind::Secret, password::MAX_LENGTH, cx),
            in_settings: false,
            copied: None,
            asked: None,
            asked_files: None,
        }
    }

    fn show(&mut self, status: Status, window: &mut Window, cx: &mut Context<Self>) {
        let is_asking = |status: &Status| matches!(status.activity, Activity::Asking { .. });
        if is_asking(&status) && !self.status.as_ref().is_some_and(is_asking) {
            // Someone is waiting for an answer.
            self.asked = Some(Instant::now());
            window.activate_window();
            window.request_attention();
            count_down(window, cx);
        }
        let offers = |status: &Status| {
            let stage = status.transfer.as_ref().map(|t| t.stage);
            stage == Some(Stage::Asking)
        };
        if offers(&status) && !self.status.as_ref().is_some_and(offers) {
            self.asked_files = Some(Instant::now());
            window.activate_window();
            window.request_attention();
        }
        if status.activity != Activity::Idle {
            self.in_settings = false;
        }
        let was_hosting = self.is_hosting();
        self.status = Some(status);
        if self.is_hosting() && !was_hosting {
            Bar::open(self.core.clone(), cx.entity(), cx);
        }
        cx.notify();
    }

    fn is_hosting(&self) -> bool {
        let activity = self.status.as_ref().map(|status| &status.activity);
        matches!(activity, Some(Activity::Hosting { .. }))
    }

    /// How long until someone can be let in. The prompt jumps in front of whatever
    /// the user was doing, so a click that was already on its way mustn't count.
    /// And the first time, there's something to read.
    fn wait_left(&self) -> Duration {
        let known = self
            .status
            .as_ref()
            .is_some_and(|s| matches!(s.activity, Activity::Asking { known: true, .. }));
        let wait = if known { TOO_QUICK } else { READ_FIRST };
        self.asked
            .map_or(wait, |at| wait.saturating_sub(at.elapsed()))
    }

    fn accept(&self, control: bool) {
        if self.wait_left().is_zero() {
            self.core.accept(control);
        }
    }

    /// The question jumps in front, so a click that was on its way doesn't count.
    fn save_files(&self) {
        if self.asked_files.is_none_or(|at| at.elapsed() >= TOO_QUICK) {
            self.core.answer_files(true);
        }
    }

    fn pick_files(&self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        let core = self.core.clone();
        cx.spawn(async move |_, _| {
            if let Ok(Ok(Some(paths))) = picked.await {
                core.send_files(paths);
            }
        })
        .detach();
    }

    fn field(&mut self, which: Which) -> &mut Field {
        match which {
            Which::Target => &mut self.target,
            Which::Code => &mut self.code,
            Which::Server => &mut self.server,
            Which::Username => &mut self.username,
            Which::OwnServer => &mut self.own_server,
            Which::ServerKey => &mut self.server_key,
            Which::Password => &mut self.password,
        }
    }

    /// The boxes on the screen, in the order that Tab goes through them.
    fn order(&self) -> &'static [Which] {
        if self.in_settings {
            &[
                Which::Username,
                Which::Password,
                Which::OwnServer,
                Which::ServerKey,
            ]
        } else if self.target.is_number() {
            &[Which::Target, Which::Code, Which::Server]
        } else {
            &[Which::Target, Which::Code]
        }
    }

    fn key(
        &mut self,
        which: Which,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let pasting = key.modifiers.control && key.key == "v";
        match key.key.as_str() {
            "enter" if self.in_settings => return self.save_settings(window, cx),
            "enter" => return self.connect(window, cx),
            "escape" if self.in_settings => self.in_settings = false,
            "tab" => {
                let order = self.order();
                let step = if key.modifiers.shift {
                    order.len() - 1
                } else {
                    1
                };
                let at = order.iter().position(|w| *w == which).unwrap_or(0);
                let next = order[(at + step) % order.len()];
                self.field(next).focus.clone().focus(window, cx);
            }
            "backspace" if key.modifiers.control => self.field(which).text.clear(),
            "backspace" => {
                self.field(which).text.pop();
            }
            _ => {
                let mut typed = if pasting {
                    self.field(which).text.clear();
                    cx.read_from_clipboard().and_then(|item| item.text())
                } else {
                    key.key_char.clone()
                };
                // A whole address, such as "123 456 789 @ friend", fills two boxes.
                if let Some((id, server)) = typed.as_deref().and_then(|t| t.split_once('@'))
                    && pasting
                    && which == Which::Target
                {
                    self.server.text.clear();
                    self.server.add(server);
                    typed = Some(id.to_owned());
                }
                let was_id = is_valid_id(&self.target.text);
                self.field(which).add(&typed.unwrap_or_default());
                if which == Which::Target && is_valid_id(&self.target.text) && !was_id {
                    self.code.focus.focus(window, cx);
                }
            }
        }
        cx.notify();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_number = self.target.is_number();
        if is_number && !is_valid_id(&self.target.text) {
            self.target.focus.focus(window, cx);
        } else if !password::is_code(&self.code.text) && self.code.text.len() < password::MIN_LENGTH
        {
            self.code.focus.focus(window, cx);
        } else {
            let code = std::mem::take(&mut self.code.text);
            // Usernames know their server.
            let server = if is_number {
                self.server.text.clone()
            } else {
                String::new()
            };
            self.core.connect(self.target.text.clone(), server, code);
        }
        cx.notify();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = &self.status else {
            return;
        };
        let username = status.username.as_ref().map(|u| u.name.clone());
        self.username.text = username.unwrap_or_default();
        self.own_server.text = if status.server == Server::standard() {
            String::new()
        } else {
            status.server.name().to_owned()
        };
        // Never shown again, only replaced.
        self.server_key.text.clear();
        self.password.text.clear();
        self.in_settings = true;
        self.username.focus.focus(window, cx);
        cx.notify();
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_same = Server::parse(&self.own_server.text)
            .or_else(|| self.own_server.text.is_empty().then(Server::standard))
            .is_some_and(|server| self.status.as_ref().is_some_and(|s| s.server == server));
        let password = std::mem::take(&mut self.password.text);
        self.core.set_username(self.username.text.clone());
        if !is_same || !self.server_key.text.is_empty() {
            let key = std::mem::take(&mut self.server_key.text);
            self.core.set_server(self.own_server.text.clone(), key);
        } else if !password.is_empty() {
            self.core.set_password(password);
        }
        self.in_settings = false;
        self.copied = None;
        self.target.focus.focus(window, cx);
        cx.notify();
    }

    fn settings_card(&self, status: &Status, window: &Window, cx: &mut Context<Self>) -> Div {
        let standard = Server::standard();
        card()
            .child(heading("Settings".into()))
            .child(label("Username"))
            .child(self.input(Which::Username, "None".into(), window, cx))
            .child(note(
                "People can call this PC by its username, without seeing its ID or server. It comes with a secret key.",
            ))
            .when_some(status.username.clone(), |card, _| {
                card.child(
                    row()
                        .child(note("Shared the key with the wrong person?").flex_1())
                        .child(button("new-key", "New key", false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.core.new_username_key();
                                this.in_settings = false;
                                cx.notify();
                            },
                        ))),
                )
            })
            .child(label("Permanent password"))
            .child(self.input(
                Which::Password,
                if status.has_password {
                    "Set. Type a new one to change it".into()
                } else {
                    "None".into()
                },
                window,
                cx,
            ))
            .child(note(
                "For your own PCs: it lets you in when nobody is there to say yes. If someone tells you to set it, it's a scam.",
            ))
            .when(status.has_password, |card| {
                card.child(
                    row().child(note("Go back to one-time codes only?").flex_1()).child(
                        button("no-password", "Remove password", false).on_click(cx.listener(
                            |this, _, _, _| this.core.set_password(String::new()),
                        )),
                    ),
                )
            })
            .child(
                row()
                    .child(note("Open popdesk when I sign in").flex_1())
                    .child(
                        switch("startup", status.starts_with_windows).on_click(cx.listener(move |this, _, _, _| {
                            let on = this.status.as_ref().is_some_and(|s| s.starts_with_windows);
                            this.core.start_with_windows(!on);
                        })),
                    ),
            )
            .child(label("Server"))
            .child(self.input(Which::OwnServer, standard.name().to_owned(), window, cx))
            .child(self.input(Which::ServerKey, "Server key, if it has one".into(), window, cx))
            .child(note(
                "The name of the Cloudflare account your server runs in, or its address. This PC gets another ID there. The server's owner can see that ID, the version of popdesk, and when and how long this PC is online and in calls.",
            ))
            .when(status.blocked > 0, |card| {
                let count = match status.blocked {
                    1 => "1 PC is blocked.".into(),
                    many => format!("{many} PCs are blocked."),
                };
                card.child(
                    row().child(note(count)).child(
                        button("unblock", "Unblock all", false)
                            .on_click(cx.listener(|this, _, _, _| this.core.unblock_all())),
                    ),
                )
            })
    }

    fn settings_buttons(&self, cx: &mut Context<Self>) -> Div {
        row()
            .child(
                button("cancel-settings", "Cancel", false)
                    .flex_1()
                    .large()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.in_settings = false;
                        cx.notify();
                    })),
            )
            .child(
                button("save-settings", "Save", true)
                    .flex_1()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.save_settings(window, cx);
                    })),
            )
    }

    fn copy_button(&self, id: &'static str, text: String, cx: &mut Context<Self>) -> Stateful<Div> {
        let label = if self.copied == Some(id) {
            "Copied"
        } else {
            "Copy"
        };
        button(id, label, false).on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            this.copied = Some(id);
            cx.notify();
        }))
    }

    /// The logo, and the way to the settings. If the desktop leaves the window's frame
    /// to popdesk, this is its title bar too.
    fn header(&self, is_idle: bool, has_frame: bool, cx: &mut Context<Self>) -> Div {
        let title = div()
            .flex()
            .flex_1()
            .items_center()
            .gap_2()
            .child(img(self.logo.clone()).size(px(28.)))
            .child(
                div()
                    .font_family(DISPLAY_FONT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(20.))
                    .child(TITLE),
            );
        let settings = || {
            only_from_here(div()).child(
                button("settings", "Settings", false)
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
        };
        row()
            .child(title.when(!has_frame, |title| {
                title.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
            }))
            .when(is_idle, |row| row.child(settings()))
            .when(!has_frame, |row| {
                let sign = |id, sign: &'static str| button(id, sign, false).text_size(px(16.));
                row.child(sign("minimize", "−").on_click(|_, window, _| window.minimize_window()))
                    .child(sign("close", "×").on_click(cx.listener(|this, _, _, cx| {
                        this.core.shutdown();
                        cx.quit();
                    })))
            })
    }

    fn own_card(&self, status: &Status, cx: &mut Context<Self>) -> Div {
        let number = |text: String| {
            div()
                .font_family(DISPLAY_FONT)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(26.))
                .child(text)
        };
        let full_address = status.my_id.as_ref().map(|id| address(id, &status.server));
        let username = match &status.username {
            Some(username) => username.to_string(),
            None if status.claiming => "Getting your username…".into(),
            None => "No username".into(),
        };
        let own_server = (status.server != Server::standard()).then(|| status.server.name());
        card()
            .child(row().child(tag("This PC", BLUE)).when_some(own_server, |row, name| {
                row.child(note(format!("Server: {name}")))
            }))
            .child(
                row()
                    .items_start()
                    .child(
                        column()
                            .child(label("ID"))
                            .child(match &status.my_id {
                                Some(id) => number(spaced(id)),
                                None => number("…".into()),
                            })
                            .when_some(full_address, |column, address| {
                                column.child(self.copy_button("copy-id", address, cx))
                            }),
                    )
                    .child(
                        column()
                            .child(label("One-time code"))
                            .child(number(in_threes(&status.code)))
                            .child(
                                button("new-code", "New code", false)
                                    .on_click(cx.listener(|this, _, _, _| this.core.new_code())),
                            ),
                    ),
            )
            .child(div().h(px(1.)).bg(color(LINE)))
            .child(
                row()
                    .child(
                        one_line(username)
                            .flex_1()
                            .when(status.username.is_none(), |line| {
                                line.text_color(color(SOFT))
                            }),
                    )
                    .when_some(status.username.as_ref(), |row, username| {
                        row.child(self.copy_button("copy-username", username.to_string(), cx))
                    }),
            )
            // A message below needs the room.
            .when(status.notice.is_none(), |card| {
                card.child(note(
                    "Only give these to someone you know. If they contacted you first, it's a scam.",
                ))
            })
    }

    fn connect_card(&self, status: &Status, window: &Window, cx: &mut Context<Self>) -> Div {
        let their_server = if status.server == Server::standard() {
            "Their server, if they have their own"
        } else {
            "Their server, such as popdesk"
        };
        card()
            .child(row().child(tag("Connect to another PC", ORANGE)))
            .child(self.input(Which::Target, "Their ID or username".into(), window, cx))
            .child(self.input(Which::Code, "Their code or password".into(), window, cx))
            .when(self.target.is_number(), |card| {
                card.child(self.input(Which::Server, their_server.into(), window, cx))
            })
            .child(
                button("connect", "Connect", true)
                    .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
            )
    }

    fn input(
        &self,
        which: Which,
        hint: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (name, field) = match which {
            Which::Target => ("target", &self.target),
            Which::Code => ("code", &self.code),
            Which::Server => ("server", &self.server),
            Which::Username => ("username", &self.username),
            Which::OwnServer => ("own-server", &self.own_server),
            Which::ServerKey => ("server-key", &self.server_key),
            Which::Password => ("password", &self.password),
        };
        let focused = field.focus.is_focused(window);
        let text = field.shown();
        let empty = text.is_empty();
        let theirs = matches!(which, Which::Target | Which::Code | Which::Server);
        let caret = || div().w(px(1.)).h(px(20.)).bg(color(INK));
        let focus = field.focus.clone();
        div()
            .id(name)
            .track_focus(&field.focus)
            .on_key_down(cx.listener(move |this, event, window, cx| {
                this.key(which, event, window, cx);
            }))
            .on_click(move |_, window, cx| focus.focus(window, cx))
            .flex()
            .items_center()
            .h(px(40.))
            .px_3()
            .rounded(px(10.))
            .bg(color(FIELD))
            .border_1()
            .border_color(color(if focused { BLUE_INK } else { FIELD_LINE }))
            .cursor_text()
            .overflow_hidden()
            .whitespace_nowrap()
            .when(empty && focused, |field| field.child(caret()))
            .child(
                div()
                    .text_size(px(16.))
                    // What belongs to the other PC is orange, as on the website.
                    .when(theirs, |text| text.text_color(color(ORANGE_INK)))
                    .when(empty, |text| text.text_color(color(SOFT)))
                    .child(if empty { hint } else { text }),
            )
            .when(!empty && focused, |field| field.child(caret()))
    }

    /// Replaces the form while something is going on.
    fn session_card(&self, activity: &Activity, cx: &mut Context<Self>) -> Option<Div> {
        let (title, detail, stop) = match activity {
            Activity::Idle => return None,
            Activity::Asking {
                who,
                name,
                username,
                known,
            } => {
                let claimed = username
                    .as_ref()
                    .map(|name| format!(" It says its username is {name}."))
                    .unwrap_or_default();
                let before = if *known {
                    "You've let this PC in before."
                } else {
                    "This is the first time this PC asks."
                };
                return Some(self.prompt(name, format!("ID {who}.{claimed} {before}"), cx));
            }
            Activity::Connecting { who } => (
                format!("Calling {who}"),
                "Looking for the other PC…".into(),
                "Cancel",
            ),
            Activity::WaitingForAccept { who } => (
                format!("Calling {who}"),
                "The code is on its way. Someone has to let you in there.".into(),
                "Cancel",
            ),
            Activity::Hosting {
                name,
                control,
                covered,
            } => {
                let detail = if *covered {
                    "Your screen is hidden right now, because a bank or password window is open. Close or minimize it to go on."
                } else {
                    "They can see your screen until you stop."
                };
                let (id, toggle) = if *control {
                    ("view-only", "Take back the mouse and keyboard")
                } else {
                    ("give-control", "Let them use the mouse and keyboard")
                };
                let control = *control;
                return Some(
                    self.stoppable(sharing_title(name, control), detail.into(), "Stop now", cx)
                        .child(self.send_button(cx))
                        .child(button(id, toggle, false).large().on_click(
                            cx.listener(move |this, _, _, _| this.core.allow_control(!control)),
                        )),
                );
            }
            Activity::Viewing { who, details } => {
                let (title, detail) = (
                    format!("Connected to {who}"),
                    format!("{details}. Press Ctrl+Alt+Enter for full screen."),
                );
                return Some(
                    self.stoppable(title, detail, "Disconnect", cx)
                        .child(self.send_button(cx))
                        .child(note("Or drop files on the picture of the other PC.")),
                );
            }
        };
        Some(self.stoppable(title, detail, stop, cx))
    }

    fn send_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        button("send-files", "Send files", false)
            .large()
            .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx)))
    }

    fn files_card(&self, transfer: &Transfer, cx: &mut Context<Self>) -> Div {
        let Transfer {
            what, done, total, ..
        } = transfer;
        let size = files::size(*total);
        let stop = |text| {
            button("stop-files", text, false)
                .on_click(cx.listener(|this, _, _, _| this.core.stop_files()))
        };
        match transfer.stage {
            Stage::Asking => card()
                .border_color(color(ORANGE))
                .child(heading("They want to send you files".into()))
                .child(one_line(format!("{what}, {size}")))
                .child(note(
                    "They go to your Downloads folder. Only take files that you expect: a program can harm your PC.",
                ))
                .child(
                    button("refuse-files", "Don't save", true)
                        .on_click(cx.listener(|this, _, _, _| this.core.answer_files(false))),
                )
                .child(
                    button("save-files", "Save", false)
                        .large()
                        .on_click(cx.listener(|this, _, _, _| this.save_files())),
                ),
            Stage::Waiting => card()
                .child(one_line(format!("Sending {what}, {size}")))
                .child(row().child(note("Someone has to say yes there.")).child(stop("Cancel"))),
            Stage::Moving => {
                let share = if *total == 0 { 1. } else { *done as f32 / *total as f32 };
                let verb = if transfer.sending { "Sending" } else { "Saving" };
                card()
                    .child(one_line(format!("{verb} {what}")))
                    .child(
                        div()
                            .h(px(6.))
                            .rounded_full()
                            .bg(color(LINE))
                            .child(div().h_full().rounded_full().bg(color(BLUE)).w(relative(share))),
                    )
                    .child(
                        row()
                            .child(note(format!("{} of {size}", files::size(*done))))
                            .child(stop("Stop")),
                    )
            }
        }
    }

    fn stoppable(
        &self,
        title: String,
        detail: String,
        stop: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        card()
            .border_color(color(BLUE))
            .child(heading(title))
            .child(note(detail))
            .child(
                // Not `on_click`: a key that arrives before the button is released cancels
                // it, so someone could prevent it by typing all the time.
                button("stop", stop, true).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.core.disconnect()),
                ),
            )
    }

    fn prompt(&self, name: &str, about: String, cx: &mut Context<Self>) -> Div {
        let wait = self.wait_left();
        let ready = wait.is_zero();
        let label = |text: &str| match wait.as_millis().div_ceil(1000) {
            0 | 1 => text.to_owned(),
            seconds => format!("{text} ({seconds})"),
        };
        let allow = |id, text: &str, control| {
            button(id, label(text), false)
                .flex_1()
                .large()
                .when(!ready, |button| button.opacity(0.5))
                .on_click(cx.listener(move |this, _, _, _| this.accept(control)))
        };
        let (view, control) = (
            allow("view", "View only", false),
            allow("control", "Allow control", true),
        );
        card()
            .border_color(color(ORANGE))
            .child(heading(format!("{name} wants to connect")))
            .child(note(about))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded(px(10.))
                    .bg(color(AMBER))
                    .text_color(color(ON_AMBER))
                    .child(heading("Did they contact you first?".into()))
                    .child(
                        "Then it's a scam. Banks, Microsoft and the police never ask to see your PC. Only go on if you asked someone you know for help.",
                    ),
            )
            .when(!guard::sees_windows(), |card| {
                card.child(note(
                    "On this desktop, popdesk can't hide your bank or passwords. Close them first.",
                ))
            })
            .child(
                button("decline", "Decline", true)
                    .on_click(cx.listener(|this, _, _, _| this.core.disconnect())),
            )
            .child(row().child(view).child(control))
            .child(note(
                "With control, they can also use your mouse, keyboard and copied text.",
            ))
            .when(!guard::sees_windows(), |card| {
                card.child(note(
                    "Your desktop may ask you too. Switch on remote interaction there, and press Share.",
                ))
            })
            .child(
                button("block", "Decline and block this PC", false)
                    .on_click(cx.listener(|this, _, _, _| this.core.block())),
            )
    }
}

/// Redraws while the buttons of the prompt are waiting.
fn count_down(window: &mut Window, cx: &mut Context<MainWindow>) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let left = this.update(cx, |this, cx| {
                cx.notify();
                this.wait_left()
            });
            if left.is_ok_and(|left| left.is_zero()) || this.upgrade().is_none() {
                return;
            }
        }
    })
    .detach();
}

/// Stays above everything while another PC sees this one, so nobody forgets it or
/// is told that it's over.
struct Bar {
    core: Core,
    main: Entity<MainWindow>,
}

impl Bar {
    const SIZE: (f32, f32) = (440., 44.);

    fn open(core: Core, main: Entity<MainWindow>, cx: &mut App) {
        let Some(display) = cx.primary_display() else {
            return;
        };
        let (screen, (width, height)) = (display.bounds(), Self::SIZE);
        let corner = point(screen.center().x - px(width / 2.), screen.origin.y);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                corner,
                size(px(width), px(height)),
            ))),
            titlebar: None,
            focus: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                cx.observe_in(&main, window, |this: &mut Self, _, window, cx| {
                    this.close_when_over(window, cx);
                    cx.notify();
                })
                .detach();
                Self { core, main }
            })
        });
        cx.spawn(async move |cx| {
            // It may be over before the bar has opened.
            if let Ok(bar) = opened.await {
                let _ = bar.update(cx, Self::close_when_over);
            }
        })
        .detach();
    }

    fn close_when_over(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.main.read(cx).is_hosting() {
            window.remove_window();
        }
    }
}

impl Render for Bar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        follow_theme(window);
        let activity = self.main.read(cx).status.as_ref().map(|s| &s.activity);
        let text = match activity {
            Some(Activity::Hosting { covered: true, .. }) => {
                "Hidden: a bank or password window is open".into()
            }
            Some(Activity::Hosting { name, control, .. }) => sharing_title(name, *control),
            _ => String::new(),
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .bg(color(CARD))
            .border_1()
            .border_color(color(ORANGE))
            .text_color(color(INK))
            .text_size(px(14.))
            .font_family(TEXT_FONT)
            .child(div().size(px(8.)).rounded_full().bg(color(ORANGE)))
            .child(one_line(text).flex_1())
            .child(
                button("bar-stop", "Stop", true)
                    .h(px(30.))
                    .text_size(px(14.))
                    .on_click(cx.listener(|this, _, _, _| this.core.disconnect())),
            )
    }
}

/// For everything that the other PC mustn't press. It may stop its own session, so a
/// flood of its clicks can't keep the person here from doing that.
fn only_from_here(part: Div) -> Div {
    let ignore = |cx: &mut App| {
        if guard::may_be_remote() {
            cx.stop_propagation();
        }
    };
    part.capture_any_mouse_down(move |_, _, cx| ignore(cx))
        .capture_key_down(move |_, _, cx| ignore(cx))
}

fn sharing_title(name: &str, control: bool) -> String {
    if control {
        format!("{name} controls this PC")
    } else {
        format!("{name} sees this screen")
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        follow_theme(window);
        // GNOME leaves the frame to every program.
        let has_frame = window.window_decorations() == Decorations::Server;
        let page = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(color(PAGE))
            .text_color(color(INK))
            .text_size(px(14.))
            .font_family(TEXT_FONT)
            .when(!has_frame, |page| page.border_1().border_color(color(LINE)));
        let Some(status) = self.status.clone() else {
            return page;
        };
        let (dot, connection) = if status.online {
            (GREEN, "Ready")
        } else if status.locked {
            (AMBER, "This server needs its key. Add it in Settings.")
        } else if status.not_set_up {
            (
                AMBER,
                "This server isn't set up yet. Its owner has to do that.",
            )
        } else if status.unreachable {
            (AMBER, "Can't reach the server, still trying…")
        } else {
            (AMBER, "Connecting to the server…")
        };
        // While someone is asking or watching, there's nothing else on this window.
        // It would show them the next code, and the key of the username.
        let cards = if self.in_settings {
            vec![only_from_here(self.settings_card(&status, window, cx))]
        } else {
            let transfer = status.transfer.as_ref();
            match self.session_card(&status.activity, cx) {
                Some(card) => {
                    // A question comes first.
                    let asking = transfer.is_some_and(|t| t.stage == Stage::Asking);
                    let mut cards = vec![card];
                    cards.extend(transfer.map(|t| only_from_here(self.files_card(t, cx))));
                    if asking {
                        cards.reverse();
                    }
                    cards
                }
                None => vec![
                    only_from_here(self.own_card(&status, cx)),
                    only_from_here(self.connect_card(&status, window, cx)),
                ],
            }
        };
        let in_session = matches!(
            status.activity,
            Activity::Hosting { .. } | Activity::Viewing { .. }
        );
        let is_idle = !self.in_settings && status.activity == Activity::Idle;
        // The settings don't fit on a small screen, so this part can scroll.
        page.when(is_idle || !has_frame, |page| {
            page.child(self.header(is_idle, has_frame, cx))
        })
        .child(
            div()
                .id("cards")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_3()
                .overflow_y_scroll()
                .children(cards.into_iter().map(|card| card.flex_none()))
                .when_some(status.notice, |page, notice| {
                    page.child(div().px_1().text_color(color(ORANGE_INK)).child(notice))
                })
                .when(in_session, |page| {
                    page.on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                        this.core.send_files(paths.0.to_vec());
                    }))
                }),
        )
        .when(self.in_settings, |page| {
            page.child(only_from_here(self.settings_buttons(cx)))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_1()
                .text_size(px(12.))
                .text_color(color(SOFT))
                .child(div().size(px(8.)).rounded_full().bg(color(dot)))
                .child(connection)
                .child(div().flex_1())
                .child(version()),
        )
    }
}

fn color(Tone(light, dark): Tone) -> Rgba {
    rgb(if IS_DARK.load(Ordering::Relaxed) {
        dark
    } else {
        light
    })
}

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .rounded(px(14.))
        .bg(color(CARD))
        .border_1()
        .border_color(color(LINE))
}

/// Says which PC a card is about.
fn tag(text: &'static str, tone: Tone) -> Div {
    div()
        .px_2()
        .py(px(2.))
        .rounded(px(6.))
        .bg(color(tone))
        .text_color(color(WHITE))
        .font_family(DISPLAY_FONT)
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(13.))
        .child(text)
}

fn switch(id: &'static str, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .when(on, |track| track.justify_end())
        .w(px(42.))
        .h(px(24.))
        .p(px(3.))
        .rounded_full()
        .bg(color(if on { BLUE } else { FIELD_LINE }))
        .cursor_pointer()
        .child(div().size(px(18.)).rounded_full().bg(color(WHITE)))
}

fn row() -> Div {
    div().flex().items_center().justify_between().gap_2()
}

fn column() -> Div {
    div().flex().flex_col().items_start().gap_1()
}

/// Cut off where there's no more room.
fn one_line(text: String) -> Div {
    div().min_w_0().truncate().child(text)
}

fn label(text: &'static str) -> Div {
    div().text_color(color(SOFT)).child(text)
}

fn heading(text: String) -> Div {
    div()
        .font_family(DISPLAY_FONT)
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(18.))
        .child(text)
}

fn note(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.))
        .text_color(color(SOFT))
        .child(text.into())
}

/// The website's buttons: a blue one for what most people want, and quiet ones.
fn button(id: &'static str, text: impl Into<SharedString>, primary: bool) -> Stateful<Div> {
    let button = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .font_family(DISPLAY_FONT)
        .cursor_pointer()
        .child(text.into());
    if primary {
        let (top, bottom) = (color(BLUE_TOP), color(BLUE));
        button
            .large()
            .text_color(color(WHITE))
            .border_color(color(BLUE_DEEP))
            .bg(linear_gradient(
                180.,
                linear_color_stop(top, 0.),
                linear_color_stop(bottom, 1.),
            ))
            .hover(|style| style.bg(color(BLUE_DEEP)))
    } else {
        button
            .h(px(32.))
            .px_3()
            .rounded(px(10.))
            .text_size(px(14.))
            .border_color(color(LINE))
            // A little lighter than the card it's on, so it looks like a button.
            .bg(color(PRESS))
            .hover(|style| style.bg(color(LINE)))
    }
}

trait Large {
    /// As large as the buttons on the website.
    fn large(self) -> Self;
}

impl Large for Stateful<Div> {
    fn large(self) -> Self {
        self.h(px(40.)).px_4().rounded(px(12.)).text_size(px(16.))
    }
}

/// "1234567" as "123 456 7", the way the other PC shows it.
fn in_threes(digits: &str) -> String {
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && at % 3 == 0 {
            text.push(' ');
        }
        text.push(digit);
    }
    text
}

fn version() -> String {
    let version = env!("POPDESK_VERSION");
    match option_env!("POPDESK_BUILD") {
        Some(build) => format!("Version {version}, build {build}"),
        None => format!("Version {version}, development"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_digits_while_typing() {
        assert_eq!(in_threes(""), "");
        assert_eq!(in_threes("123"), "123");
        assert_eq!(in_threes("1234567"), "123 456 7");
    }
}
