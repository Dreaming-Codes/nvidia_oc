mod instruments;
mod model;
mod theme;

use theme::{Palette, Theme};

use crate::{AuthHelper, ClockDomain};
use clap::Parser;
use gpui::{
    div, prelude::*, px, relative, rgb, size, App, Bounds, Context, Div, FocusHandle, FontWeight,
    MouseButton, PathPromptOptions, Pixels, QuitMode, Stateful, TitlebarOptions, Window,
    WindowBounds, WindowOptions,
};
use instruments::{dial, icon, logo, trace};
use model::*;
use nvml_wrapper::Nvml;
use rustix::process::{getegid, geteuid, getgid, getuid};
use std::{cell::Cell, path::PathBuf, rc::Rc, time::Duration};

const PANEL: u32 = 0x11292f;
const SUBTLE: u32 = 0xaac2c6;
const MINT: u32 = 0x66ecd0;

#[derive(Parser)]
#[command(
    version,
    about = "Open the NVIDIA OC desktop GPU tuner",
    after_help = "Run as a regular user. Keep a terminal open for sudo or doas (checked in that order).
Use --auth pkexec with an administrator-configured /etc/nvidia_oc-pkexec.json.
Denied requests are never retried."
)]
struct Desktop {
    #[arg(short, long, help = "Load and save profiles at this path")]
    file: Option<PathBuf>,
    #[arg(long, help = "Use simulated GPUs without accessing hardware")]
    demo: bool,
    #[arg(
        long,
        value_enum,
        conflicts_with = "demo",
        help = "Choose the authorization helper for Apply and Clear lock"
    )]
    auth: Option<AuthHelper>,
}

pub fn run() {
    let Desktop { demo, file, auth } = Desktop::parse();
    let uid = getuid();
    if uid.is_root()
        || uid != geteuid()
        || getgid() != getegid()
        || ["PKEXEC_UID", "SUDO_UID", "DOAS_USER"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
    {
        eprintln!("Run the desktop as a regular user. Apply and Clear lock request authorization separately.");
        std::process::exit(1);
    }
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let bounds = Bounds::centered(None, size(px(1000.), px(700.)), cx);
            let opening = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(880.), px(640.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("NVIDIA OC".into()),
                        ..Default::default()
                    }),
                    app_id: Some("nvidia_oc".into()),
                    ..Default::default()
                },
                move |window, cx| cx.new(|cx| Tuner::new(demo, file, auth, window, cx)),
            );
            cx.spawn(async move |cx| {
                if let Err(e) = opening.await {
                    eprintln!("Could not open NVIDIA OC. {e:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
}

fn row() -> Div {
    div().flex().items_center()
}
fn label(text: impl Into<String>, size: f32, color: u32) -> Div {
    div()
        .text_size(px(size))
        .text_color(rgb(color))
        .child(text.into())
}
fn button(id: &'static str, colors: &'static Palette) -> Stateful<Div> {
    row()
        .id(id)
        .tab_index(0)
        .cursor_pointer()
        .justify_center()
        .gap_2()
        .rounded(px(8.))
        .px(px(12.))
        .h(px(38.))
        .border_1()
        .border_color(gpui::transparent_black())
        .text_size(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .hover(move |d| {
            d.bg(rgb(if matches!(id, "apply" | "retry" | "confirm-reset") {
                colors.primary_hover
            } else {
                colors.hover
            }))
        })
        .focus_visible(|d| d.border_color(rgb(0x229ce3)))
}

enum Activity {
    Idle,
    PickingFile,
    Confirming(Reset),
    Applying(ApplyCancel),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reset {
    Pending(&'static str),
    Only(ClockDomain),
}

struct Tuner {
    theme: Theme,
    demo: bool,
    file: Option<PathBuf>,
    auth: Option<AuthHelper>,
    nvml: Option<Nvml>,
    cards: Vec<Card>,
    selected: usize,
    history: Vec<Sample>,
    tick: u32,
    locks: bool,
    menu: bool,
    activity: Activity,
    reset_buttons: [FocusHandle; 2],
    apply_button: FocusHandle,
    status: String,
    error: bool,
    focus: FocusHandle,
    fields: [FocusHandle; 8],
    input: Option<(usize, String)>,
    dragging: Option<usize>,
    tracks: [Rc<Cell<Bounds<Pixels>>>; 8],
}

impl Tuner {
    fn new(
        demo: bool,
        file: Option<PathBuf>,
        auth: Option<AuthHelper>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let tuner = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            tuner
                .update(cx, |this, cx| {
                    if matches!(this.activity, Activity::Applying(_)) {
                        this.report(Ok("Wait for Apply or press Esc to cancel.".into()));
                        cx.notify();
                        return false;
                    }
                    true
                })
                .unwrap_or(true)
        });
        let mut this = Self {
            theme: Theme::load(window.appearance()),
            demo,
            file,
            auth,
            nvml: None,
            cards: vec![],
            selected: 0,
            tick: 0,
            history: vec![],
            locks: false,
            menu: false,
            activity: Activity::Idle,
            reset_buttons: std::array::from_fn(|_| cx.focus_handle().tab_index(0).tab_stop(true)),
            apply_button: cx.focus_handle().tab_index(0),
            status: String::new(),
            error: false,
            focus,
            fields: std::array::from_fn(|_| cx.focus_handle().tab_index(0).tab_stop(true)),
            input: None,
            dragging: None,
            tracks: Default::default(),
        };
        for field in &this.fields {
            cx.on_blur(field, window, |this, _, cx| {
                this.commit_input();
                cx.notify();
            })
            .detach();
        }
        this.connect();
        cx.spawn(async |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            if this
                .update(cx, |this, cx| {
                    if !this.cards.is_empty() {
                        this.sample();
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        })
        .detach();
        this
    }

    fn connect(&mut self) {
        if self.demo {
            self.cards = vec![demo_card(0), demo_card(1)];
        } else {
            let connected = Nvml::init().and_then(|nvml| {
                let count = nvml.device_count()?;
                self.cards = (0..count)
                    .filter_map(|i| {
                        nvml.device_by_index(i)
                            .ok()
                            .and_then(|gpu| Card::read(i, gpu))
                    })
                    .collect();
                self.nvml = Some(nvml);
                Ok(())
            });
            if let Err(e) = connected {
                self.status = format!("NVML could not connect. {e}");
                return;
            }
            if self.cards.is_empty() {
                self.status = "No accessible NVIDIA GPUs with a readable UUID found.".into();
                return;
            }
        }
        self.select(0);
    }

    fn select(&mut self, i: usize) {
        if !matches!(self.activity, Activity::Idle) {
            return;
        }
        self.selected = i;
        self.menu = false;
        self.input = None;
        self.status.clear();
        self.history.clear();
        for _ in 0..if self.demo { 40 } else { 1 } {
            self.sample();
        }
    }

    fn sample(&mut self) {
        let card = &self.cards[self.selected];
        let s = match &self.nvml {
            Some(nvml) => sample(nvml, &card.target),
            None => demo_sample(card, self.tick),
        };
        self.tick += 1;
        if self.history.len() == 40 {
            self.history.remove(0);
        }
        self.history.push(s);
    }

    fn report(&mut self, result: Result<String, String>) {
        self.error = result.is_err();
        self.status = result.unwrap_or_else(|e| e);
    }

    fn profile(&mut self, save: bool, cx: &mut Context<Self>) {
        if !matches!(self.activity, Activity::Idle) {
            return;
        }
        self.commit_input();
        if let Some(path) = self.file.clone() {
            self.use_file(save, path);
            cx.notify();
            return;
        }
        self.menu = false;
        self.activity = Activity::PickingFile;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| ".".into());
        let filename = if self.demo {
            "nvidia_oc.demo.json"
        } else {
            "nvidia_oc.json"
        };
        let save_prompt = save.then(|| cx.prompt_for_new_path(&home, Some(filename)));
        let load_prompt = (!save).then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("Load profile".into()),
            })
        });
        cx.spawn(async move |this, cx| {
            let result = if let Some(prompt) = save_prompt {
                prompt.await
            } else {
                load_prompt
                    .unwrap()
                    .await
                    .map(|result| result.map(|v| v.and_then(|mut paths| paths.pop())))
            };
            let _ = this.update(cx, |this, cx| {
                this.activity = Activity::Idle;
                match result {
                    Ok(Ok(Some(path))) => this.use_file(save, path),
                    Ok(Ok(None)) => (),
                    _ => this.report(Err(if this.demo {
                        "File picker unavailable. Run nvidia_oc_gui --demo --file PATH.".into()
                    } else {
                        "File picker unavailable. Run nvidia_oc_gui --file PATH.".into()
                    })),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn use_file(&mut self, save: bool, path: PathBuf) {
        let card = &mut self.cards[self.selected];
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let result = if save {
            card.save(&path).map(|outcome| match outcome {
                SaveOutcome::Saved => format!("Saved {name}"),
                SaveOutcome::KeptExistingValues => {
                    "Saved. Kept settings missing from the draft.".into()
                }
                SaveOutcome::SkippedSnapshots => {
                    "Saved. Skipped unavailable or unverified values.".into()
                }
            })
        } else {
            card.load(&path).map(|_| format!("Loaded {name}"))
        };
        self.report(result);
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.activity, Activity::Idle) {
            return;
        }
        self.commit_input();
        self.menu = false;
        let card = &mut self.cards[self.selected];
        if card.change_count() == 0 {
            return;
        }
        if let Err(e) = card.validate_draft() {
            self.report(Err(e));
        } else if let Some(domains) = card.reset_domains() {
            self.confirm_reset(Reset::Pending(domains), window, cx);
        } else {
            self.submit(None, cx);
        }
        cx.notify();
    }

    fn confirm_reset(&mut self, reset: Reset, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.activity, Activity::Idle) {
            return;
        }
        self.menu = false;
        self.activity = Activity::Confirming(reset);
        self.dragging = None;
        window.focus(&self.reset_buttons[0], cx);
        cx.notify();
    }

    fn submit(&mut self, clear_only: Option<ClockDomain>, cx: &mut Context<Self>) {
        let card = &mut self.cards[self.selected];
        let (submission, args) = card.submission(clear_only);
        if self.demo {
            if let Some(domain) = clear_only {
                card.confirm_clear(domain);
                self.report(Ok("Lock cleared in demo mode".into()));
            } else {
                card.current = card.draft;
                card.revert();
                self.report(Ok("Applied in demo mode".into()));
            }
            return;
        }
        let guard = match TerminalInterruptGuard::install() {
            Ok(guard) => guard,
            Err(e) => {
                self.report(Err(format!("Could not prepare terminal cancellation. {e}")));
                cx.notify();
                return;
            }
        };
        let cancel = ApplyCancel::default();
        self.activity = Activity::Applying(cancel.clone());
        let auth = self.auth;
        self.report(Ok(match auth {
            Some(AuthHelper::Pkexec) => "Applying… Esc to cancel.".into(),
            _ => "Check terminal. Esc to cancel.".into(),
        }));
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { model::apply(args, auth, cancel) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let readback = this
                    .nvml
                    .as_ref()
                    .filter(|_| clear_only.is_none())
                    .and_then(|n| submission.target.resolve(n).ok())
                    .map(|gpu| read_values(&gpu));
                let status = submission.finish(&mut this.cards, result, readback);
                this.report(match clear_only {
                    Some(_) => status.map(|_| "Clock lock cleared".into()),
                    None => status,
                });
                this.activity = Activity::Idle;
                cx.notify();
            });
            drop(guard);
        })
        .detach();
    }

    fn answer_reset(&mut self, clear: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Activity::Confirming(reset) = self.activity else {
            return;
        };
        self.activity = Activity::Idle;
        let clear_only = match reset {
            Reset::Pending(_) => {
                window.focus(&self.apply_button, cx);
                None
            }
            Reset::Only(domain) => {
                window.focus(&self.focus, cx);
                Some(domain)
            }
        };
        if clear {
            self.submit(clear_only, cx);
        }
        cx.notify();
    }

    fn reset_dialog(&self, reset: Reset, cx: &mut Context<Self>) -> Div {
        let colors = self.theme.colors();
        let index = self.cards[self.selected].target.index;
        let domains = match reset {
            Reset::Pending(domains) => domains,
            Reset::Only(ClockDomain::Core) => "core clock lock",
            Reset::Only(ClockDomain::Memory) => "memory clock lock",
        };
        let warning = match (reset, self.demo) {
            (Reset::Only(_), true) => "This clears only the simulated lock. Pending edits stay unapplied.",
            (Reset::Only(_), false) => "The driver cannot report existing locks. This clears the current lock even if another app set it. Pending edits stay unapplied.",
            (Reset::Pending(_), true) => "This clears the simulated lock and applies all pending changes in demo mode.",
            (Reset::Pending(_), false) => "This clears the current lock even if another app set it. Other pending changes will also be applied.",
        };
        row()
            .absolute()
            .size_full()
            .occlude()
            .justify_center()
            .bg(rgb(PANEL).alpha(0.6))
            .child(
                div()
                    .w(px(480.))
                    .p_6()
                    .rounded_xl()
                    .shadow_lg()
                    .bg(rgb(colors.field))
                    .child(
                        label(format!("Clear GPU {index}’s {domains}?"), 19., colors.text)
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        label(warning, 15., colors.muted)
                            .mt_3()
                            .line_height(px(22.)),
                    )
                    .child(
                        row()
                            .mt_6()
                            .justify_end()
                            .gap_3()
                            .child(
                                button("cancel-reset", colors)
                                    .track_focus(&self.reset_buttons[0])
                                    .focus(|d| d.border_color(rgb(0x229ce3)))
                                    .child("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.answer_reset(false, window, cx)
                                    })),
                            )
                            .child(
                                button("confirm-reset", colors)
                                    .track_focus(&self.reset_buttons[1])
                                    .focus(|d| d.border_color(rgb(0x229ce3)))
                                    .bg(rgb(colors.accent))
                                    .text_color(rgb(colors.on_accent))
                                    .child(match reset {
                                        Reset::Pending(_) => "Clear and apply",
                                        Reset::Only(_) => "Clear lock",
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.answer_reset(true, window, cx)
                                    })),
                            ),
                    ),
            )
    }

    fn set(&mut self, i: usize, n: i64) {
        let card = &mut self.cards[self.selected];
        let (lo, hi) = card.ranges[i];
        card.edit(i, n.clamp(lo, hi));
        self.status.clear();
        self.input = None;
    }

    fn slide(&mut self, i: usize, x: Pixels) {
        let b = self.tracks[i].get();
        let t = ((x - b.origin.x) / b.size.width).clamp(0., 1.);
        let (lo, hi) = self.cards[self.selected].ranges[i];
        let step = match i {
            POWER => 1000,
            TEMP => 1,
            CORE => 5,
            _ => 25,
        };
        let n = lo as f32 + t * (hi - lo) as f32;
        self.set(
            i,
            if t == 0. {
                lo
            } else if t == 1. {
                hi
            } else {
                (n / step as f32).round() as i64 * step
            },
        );
    }

    fn commit_input(&mut self) {
        let Some((i, text)) = self.input.take() else {
            return;
        };
        let (lo, hi) = self.cards[self.selected].ranges[i];
        let scale = if i == POWER { 1000. } else { 1. };
        let n = text.parse::<f64>().ok().map(|n| (n * scale).round() as i64);
        if let Some(value) = n.filter(|n| (lo..=hi).contains(n)) {
            self.set(i, value);
        } else {
            self.report(Err(format!(
                "Enter {} to {}.",
                display(i, lo),
                display(i, hi)
            )));
        }
    }

    fn key(&mut self, i: usize, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let card = &self.cards[self.selected];
        let (lo, hi) = card.ranges[i];
        let step = if i == POWER { 1000 } else { 1 };
        let current = card.draft[i].unwrap();
        match key {
            "left" | "down" => self.set(i, current - step),
            "right" | "up" => self.set(i, current + step),
            "home" => self.set(i, lo),
            "end" => self.set(i, hi),
            "escape" => self.input = None,
            "enter" | "tab" => {
                self.commit_input();
                if key == "enter" {
                    window.focus(&self.focus, cx);
                }
            }
            _ => {
                let mut text = self
                    .input
                    .as_ref()
                    .map(|(_, text)| text.clone())
                    .unwrap_or_default();
                if key == "backspace" {
                    text.pop();
                } else if key.len() == 1
                    && text.len() < 10
                    && (key.as_bytes()[0].is_ascii_digit()
                        || (key == "-" && text.is_empty() && lo < 0)
                        || (key == "." && i == POWER && !text.contains('.')))
                {
                    text.push_str(key);
                } else {
                    return;
                }
                self.input = Some((i, text));
            }
        }
        cx.notify();
    }
}

impl Tuner {
    fn monitor(&self, cx: &mut Context<Self>) -> Div {
        let card = &self.cards[self.selected];
        let now = self.history.last().unwrap();
        let metrics = [
            ("core", "Core clock", "MHz", MINT),
            ("memory", "Memory", "MHz", 0x83c7fa),
            ("bolt", "Power", "W", 0xffc073),
            ("load-gpu", "GPU load", "%", 0xb6abff),
        ];
        div()
            .flex()
            .flex_col()
            .bg(rgb(PANEL))
            .text_color(rgb(0xffffff))
            .w(relative(0.38))
            .h_full()
            .px(px(30.))
            .py(px(26.))
            .justify_between()
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap_3()
                            .child(logo())
                            .child(label("NVIDIA OC", 20., 0xffffff).font_weight(FontWeight::BOLD)),
                    )
                    .child(
                        row()
                            .gap_2()
                            .rounded_full()
                            .px_3()
                            .py_1()
                            .bg(rgb(0x213f45))
                            .child(
                                div()
                                    .size(px(7.))
                                    .bg(rgb(if self.demo { 0xffc073 } else { MINT }))
                                    .rounded_full(),
                            )
                            .child(label(
                                if self.demo { "Demo mode" } else { "Live" },
                                12.,
                                0xe2efee,
                            )),
                    ),
            )
            .child(
                row()
                    .id("device")
                    .relative()
                    .h(px(50.))
                    .gap_3()
                    .rounded(px(9.))
                    .bg(rgb(0x203c43))
                    .px_3()
                    .child(label(format!("GPU {}", card.target.index), 13., SUBTLE))
                    .child(
                        label(card.name.trim_start_matches("NVIDIA "), 15., 0xffffff)
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .truncate(),
                    )
                    .when(
                        self.cards.len() > 1 && matches!(self.activity, Activity::Idle),
                        |d| {
                            d.cursor_pointer()
                                .tab_index(0)
                                .hover(|d| d.bg(rgb(0x2d5159)))
                                .focus_visible(|d| d.bg(rgb(0x2d5159)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.menu = !this.menu;
                                    cx.notify();
                                }))
                                .child(icon("down", SUBTLE))
                        },
                    )
                    .when(self.menu && matches!(self.activity, Activity::Idle), |d| {
                        d.child(gpui::deferred(
                            div()
                                .absolute()
                                .top(px(56.))
                                .left_0()
                                .right_0()
                                .p_1()
                                .occlude()
                                .bg(rgb(0x28484f))
                                .rounded_lg()
                                .shadow_lg()
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    this.menu = false;
                                    cx.notify();
                                }))
                                .children(self.cards.iter().enumerate().map(|(i, gpu)| {
                                    row()
                                        .id(("gpu", i))
                                        .gap_2()
                                        .h(px(46.))
                                        .px_2()
                                        .rounded_md()
                                        .tab_index(0)
                                        .cursor_pointer()
                                        .hover(|d| d.bg(rgb(0x37616a)))
                                        .focus_visible(|d| d.bg(rgb(0x37616a)))
                                        .child(label(
                                            format!("GPU {}", gpu.target.index),
                                            13.,
                                            SUBTLE,
                                        ))
                                        .child(
                                            label(
                                                gpu.name.trim_start_matches("NVIDIA "),
                                                14.,
                                                0xffffff,
                                            )
                                            .flex_1()
                                            .truncate(),
                                        )
                                        .when(i == self.selected, |d| d.child(icon("check", MINT)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select(i);
                                            cx.stop_propagation();
                                            cx.notify();
                                        }))
                                })),
                        ))
                    }),
            )
            .child(row().justify_center().child(dial(now[0], card.draft[TEMP])))
            .child(div().children(metrics.into_iter().enumerate().map(
                |(i, (symbol, name, unit, color))| {
                    row()
                        .gap_3()
                        .h(px(55.))
                        .border_t_1()
                        .border_color(rgb(0x29434a))
                        .child(icon(symbol, color))
                        .child(label(name, 14., 0xdce9ea).w(px(79.)))
                        .child(trace(
                            self.history.iter().map(|s| s[i + 1]).collect(),
                            color,
                        ))
                        .child(
                            row()
                                .justify_end()
                                .w(px(98.))
                                .gap_1()
                                .child(
                                    label(
                                        now[i + 1].map(|n| n.to_string()).unwrap_or("–".into()),
                                        17.,
                                        0xffffff,
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                )
                                .child(label(unit, 12., SUBTLE)),
                        )
                },
            )))
    }

    fn theme_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let dark = self.theme == Theme::Dark;
        let colors = self.theme.colors();
        button("theme", colors)
            .w(px(38.))
            .px_0()
            .aria_label(if dark {
                "Switch to light mode"
            } else {
                "Switch to dark mode"
            })
            .child(instruments::theme_icon(dark, colors.muted))
            .on_click(cx.listener(|this, _, _, cx| {
                this.theme.toggle();
                cx.notify();
            }))
    }

    fn header(&self, cx: &mut Context<Self>) -> Div {
        let colors = self.theme.colors();
        row()
            .justify_between()
            .h(px(84.))
            .border_b_1()
            .border_color(rgb(colors.rule))
            .child(
                row().h_full().gap(px(26.)).children(
                    ["Tuning", "Clock locks"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let active = (i == 1) == self.locks;
                            row()
                                .id(("tab", i))
                                .tab_index(0)
                                .h_full()
                                .pt(px(3.))
                                .cursor_pointer()
                                .border_b(px(3.))
                                .border_color(rgb(if active {
                                    colors.accent
                                } else {
                                    colors.background
                                }))
                                .text_color(rgb(if active { colors.accent } else { colors.muted }))
                                .text_size(px(17.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .hover(|d| d.text_color(rgb(colors.accent)))
                                .focus_visible(|d| d.border_color(rgb(0x229ce3)))
                                .child(name)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.locks = i == 1;
                                    this.input = None;
                                    cx.notify();
                                }))
                        }),
                ),
            )
            .child(
                row()
                    .gap_1()
                    .child(
                        button("load", colors)
                            .child(icon("load", colors.muted))
                            .child("Load")
                            .on_click(cx.listener(|this, _, _, cx| this.profile(false, cx))),
                    )
                    .child(
                        button("save", colors)
                            .child(icon("save", colors.muted))
                            .child("Save")
                            .on_click(cx.listener(|this, _, _, cx| this.profile(true, cx))),
                    )
                    .child(div().w(px(1.)).h(px(20.)).mx_1().bg(rgb(colors.rule)))
                    .child(self.theme_button(cx)),
            )
    }

    fn slider(&self, i: usize, cx: &mut Context<Self>) -> Div {
        let colors = self.theme.colors();
        let card = &self.cards[self.selected];
        let (lo, hi) = card.ranges[i];
        let value = card.draft[i].unwrap_or(lo);
        let editable = card.editable(i);
        let fraction = |n| (n - lo) as f32 / (hi - lo).max(1) as f32;
        let pos = fraction(value).clamp(0., 1.);
        let start = fraction(0i64.max(lo)).min(pos);
        let end = fraction(0i64.max(lo)).max(pos);
        let changed = card.changed(i);
        let bounds = self.tracks[i].clone();
        let field = &self.fields[i];
        let typed = self.input.as_ref().filter(|(index, _)| *index == i);
        let value_text = if let Some((_, s)) = typed {
            format!("{s}▏")
        } else {
            display(i, value)
        };
        let name = if i >= GPU_MIN {
            if i % 2 == 0 {
                "Minimum"
            } else {
                "Maximum"
            }
        } else {
            LABELS[i]
        };
        let header = row()
            .justify_between()
            .child(
                row()
                    .gap_3()
                    .when(i < GPU_MIN, |d| {
                        d.child(icon(["core", "memory", "bolt", "temp"][i], colors.muted))
                    })
                    .child(
                        label(name, if i < GPU_MIN { 16. } else { 14. }, colors.text)
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .when(changed, |d| {
                        d.child(div().size(px(6.)).rounded_full().bg(rgb(colors.accent)))
                    })
                    .when(card.unverified(i), |d| {
                        d.child(label("Unverified", 13., colors.error))
                    }),
            )
            .child(
                row()
                    .id(("field", i))
                    .h(px(36.))
                    .min_w(px(112.))
                    .px_3()
                    .justify_center()
                    .rounded(px(7.))
                    .border_1()
                    .border_color(rgb(if changed {
                        colors.changed_border
                    } else {
                        colors.rule
                    }))
                    .bg(rgb(if changed {
                        colors.changed
                    } else {
                        colors.field
                    }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(editable, |d| {
                        d.track_focus(field)
                            .cursor_text()
                            .hover(|d| d.border_color(rgb(colors.accent)))
                            .focus(|d| d.border_color(rgb(colors.accent)).bg(rgb(colors.changed)))
                            .on_key_down(cx.listener(
                                move |this, e: &gpui::KeyDownEvent, window, cx| {
                                    this.key(i, &e.keystroke.key, window, cx)
                                },
                            ))
                    })
                    .child(label(
                        if card.draft[i].is_some() {
                            value_text
                        } else if i >= GPU_MIN {
                            "–".into()
                        } else {
                            "Unavailable".into()
                        },
                        14.,
                        if changed { colors.accent } else { colors.text },
                    )),
            );
        let track = div()
            .relative()
            .h(px(5.))
            .rounded_full()
            .bg(rgb(colors.track))
            .when(editable, |d| {
                d.child(
                    div()
                        .absolute()
                        .h_full()
                        .left(relative(start))
                        .w(relative(end - start))
                        .bg(rgb(colors.accent))
                        .rounded_full(),
                )
                .when(lo < 0, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left(relative(fraction(0)))
                            .top(px(-3.))
                            .w(px(1.))
                            .h(px(11.))
                            .bg(rgb(colors.muted)),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .left(relative(pos))
                        .ml(px(-9.))
                        .top(px(-6.5))
                        .size(px(18.))
                        .border(px(4.))
                        .border_color(rgb(colors.accent))
                        .bg(rgb(colors.field))
                        .rounded_full()
                        .shadow_sm(),
                )
            });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(header)
            .child(
                div()
                    .py(px(11.))
                    .px(px(8.))
                    .child(track)
                    .on_children_prepainted(move |children, _, _| bounds.set(children[0]))
                    .when(editable, |d| {
                        d.cursor_pointer().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                                this.dragging = Some(i);
                                window.focus(&this.fields[i], cx);
                                this.slide(i, e.position.x);
                                cx.notify();
                            }),
                        )
                    }),
            )
            .when(i < GPU_MIN, |d| {
                d.child(
                    row()
                        .justify_between()
                        .h(px(16.))
                        .when(editable, |d| {
                            d.child(label(display(i, lo), 12., colors.muted))
                                .child(label(display(i, hi), 12., colors.muted))
                        })
                        .when(!editable, |d| {
                            d.child(label(
                                "The driver does not report an adjustable range.",
                                12.,
                                colors.muted,
                            ))
                        }),
                )
            })
    }

    fn clock_group(&self, i: usize, cx: &mut Context<Self>) -> Div {
        let colors = self.theme.colors();
        let card = &self.cards[self.selected];
        let enabled = card.draft[i].is_some();
        let (name, domain) = if i == GPU_MIN {
            ("Core clock", ClockDomain::Core)
        } else {
            ("Memory clock", ClockDomain::Memory)
        };
        let unconfirmed = card.unconfirmed.contains(&domain);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap_3()
                            .child(icon(
                                if i == GPU_MIN { "core" } else { "memory" },
                                colors.accent,
                            ))
                            .child(label(name, 17., colors.text).font_weight(FontWeight::SEMIBOLD))
                            .when(!enabled && !card.changed(i), |d| {
                                d.child(
                                    row()
                                        .id(("clear-lock", i))
                                        .tab_index(0)
                                        .cursor_pointer()
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .hover(|d| d.bg(rgb(colors.hover)))
                                        .focus_visible(|d| d.bg(rgb(colors.hover)))
                                        .child(label("Clear lock…", 13., colors.accent))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_reset(Reset::Only(domain), window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        row()
                            .id(("toggle", i))
                            .tab_index(0)
                            .gap_2()
                            .cursor_pointer()
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .rounded_lg()
                            .p_1()
                            .focus_visible(|d| d.border_color(rgb(colors.accent)))
                            .child(label(
                                if !enabled && card.changed(i) {
                                    "Clear current lock"
                                } else if unconfirmed {
                                    "Lock unverified"
                                } else if enabled {
                                    "Lock range"
                                } else {
                                    "No lock requested"
                                },
                                13.,
                                if unconfirmed {
                                    colors.error
                                } else {
                                    colors.muted
                                },
                            ))
                            .child(
                                row()
                                    .w(px(40.))
                                    .h(px(24.))
                                    .rounded_full()
                                    .p(px(3.))
                                    .bg(rgb(if enabled {
                                        colors.accent
                                    } else {
                                        colors.switch_off
                                    }))
                                    .when(enabled, |d| d.justify_end())
                                    .child(div().rounded_full().size(px(18.)).bg(rgb(
                                        if enabled { colors.on_accent } else { 0xffffff },
                                    ))),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let card = &mut this.cards[this.selected];
                                card.toggle_clock(domain);
                                this.status.clear();
                                this.input = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(!enabled, |d| d.opacity(0.5))
                    .child(self.slider(i, cx))
                    .child(self.slider(i + 1, cx)),
            )
    }

    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let colors = self.theme.colors();
        let card = &self.cards[self.selected];
        let count = card.change_count();
        let changed = count > 0;
        let can_revert = changed || card.can_restage();
        let uncertain = (0..GPU_MIN).any(|i| card.unverified(i));
        let show_warning = self.status.is_empty() && (uncertain || !card.unconfirmed.is_empty());
        let status = if show_warning && uncertain {
            "Unverified value. Check Tuning.".into()
        } else if show_warning {
            "Unverified lock. Check Clock locks.".into()
        } else if self.status.is_empty() {
            match count {
                0 => "No changes".into(),
                1 => "1 change".into(),
                _ => format!("{count} changes"),
            }
        } else {
            self.status.clone()
        };
        let error = show_warning || (self.error && !self.status.is_empty());
        let message = label(
            status,
            13.,
            if error {
                colors.error
            } else if changed || !self.status.is_empty() {
                colors.accent
            } else {
                colors.muted
            },
        )
        .w_full()
        .line_clamp(if card.can_restage() { 3 } else { 4 })
        .line_height(px(18.));
        row()
            .h(px(90.))
            .gap_2()
            .border_t_1()
            .border_color(rgb(colors.rule))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .child(message)
                    .when(card.can_restage() && self.input.is_none(), |d| {
                        d.child(
                            button("restage", colors)
                                .h(px(28.))
                                .px_1()
                                .text_size(px(13.))
                                .text_color(rgb(colors.accent))
                                .child("Restage full batch")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cards[this.selected].restage();
                                    this.report(Ok(
                                        "Review all changes. Apply repeats completed writes."
                                            .into(),
                                    ));
                                    window.focus(&this.focus, cx);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                button("revert", colors)
                    .child(icon("revert", colors.muted))
                    .child("Revert")
                    .when(!can_revert, |d| {
                        d.opacity(0.5).cursor_default().tab_stop(false)
                    })
                    .when(can_revert, |d| {
                        d.on_click(cx.listener(|this, _, window, cx| {
                            let card = &mut this.cards[this.selected];
                            card.revert();
                            this.status.clear();
                            this.input = None;
                            window.focus(&this.focus, cx);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                button("apply", colors)
                    .track_focus(&self.apply_button.clone().tab_stop(changed))
                    .h(px(44.))
                    .px(px(18.))
                    .bg(rgb(colors.accent))
                    .text_color(rgb(colors.on_accent))
                    .child(icon("check", colors.on_accent))
                    .child("Apply changes")
                    .when(!changed, |d| d.opacity(0.7).cursor_default())
                    .when(changed, |d| {
                        d.on_click(cx.listener(|this, _, window, cx| this.apply(window, cx)))
                    }),
            )
    }
}

impl Render for Tuner {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = self.theme.colors();
        let root = div()
            .size_full()
            .flex()
            .bg(rgb(colors.background))
            .font_family("Inter")
            .text_color(rgb(colors.text))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, window, cx| {
                match this.activity {
                    Activity::Idle => return,
                    Activity::Applying(ref cancel) if e.keystroke.key == "escape" => {
                        this.report(cancel.interrupt());
                        cx.notify();
                    }
                    Activity::Confirming(_) => match e.keystroke.key.as_str() {
                        "escape" => this.answer_reset(false, window, cx),
                        "tab" | "left" | "right" | "up" | "down" => {
                            let next = usize::from(this.reset_buttons[0].is_focused(window));
                            window.focus(&this.reset_buttons[next], cx);
                        }
                        "enter" | "space"
                            if this.reset_buttons.iter().any(|b| b.is_focused(window)) =>
                        {
                            return
                        }
                        _ => (),
                    },
                    _ => (),
                }
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, window, cx| {
                match e.keystroke.key.as_str() {
                    "tab" if e.keystroke.modifiers.shift => window.focus_prev(cx),
                    "tab" => window.focus_next(cx),
                    "escape" => {
                        this.menu = false;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    }
                    _ => (),
                }
            }));
        if self.cards.is_empty() {
            return root
                .flex_col()
                .justify_center()
                .items_center()
                .gap_4()
                .p_8()
                .child(
                    div()
                        .absolute()
                        .top(px(23.))
                        .right(px(36.))
                        .child(self.theme_button(cx)),
                )
                .child(logo())
                .child(label("GPU unavailable", 24., colors.text))
                .child(label(self.status.clone(), 14., colors.muted).max_w(px(520.)))
                .child(label(
                    "Check the NVIDIA driver and NVML library, then try again.",
                    14.,
                    colors.muted,
                ))
                .child(
                    button("retry", colors)
                        .bg(rgb(colors.accent))
                        .text_color(rgb(colors.on_accent))
                        .child("Try again")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect();
                            cx.notify();
                        })),
                );
        }
        let controls = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .px(px(36.))
            .child(self.header(cx))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .justify_around()
                    .py(px(12.))
                    .when(!self.locks, |d| {
                        d.children((0..4).map(|i| self.slider(i, cx)))
                    })
                    .when(self.locks, |d| {
                        d.child(self.clock_group(GPU_MIN, cx))
                            .child(div().h(px(1.)).bg(rgb(colors.rule)))
                            .child(self.clock_group(MEM_MIN, cx))
                    }),
            )
            .child(self.footer(cx));
        root.on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, _, cx| {
            if let Some(i) = this.dragging {
                if e.pressed_button == Some(MouseButton::Left) {
                    this.slide(i, e.position.x);
                    cx.notify();
                } else {
                    this.dragging = None;
                }
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.dragging = None),
        )
        .child(self.monitor(cx))
        .child(controls)
        .map(|root| match self.activity {
            Activity::Idle => root,
            Activity::Confirming(domains) => root.child(self.reset_dialog(domains, cx)),
            _ => root.child(
                div()
                    .absolute()
                    .size_full()
                    .occlude()
                    .bg(rgb(PANEL).alpha(0.12)),
            ),
        })
    }
}
