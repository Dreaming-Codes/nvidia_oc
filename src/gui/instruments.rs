use super::{label, row, MINT, PANEL, SUBTLE};
use gpui::{
    canvas, div, point, prelude::*, px, rgb, FontWeight, PathBuilder, Pixels, Point, Window,
};

fn line(
    window: &mut Window,
    color: u32,
    width: f32,
    points: impl IntoIterator<Item = Point<Pixels>>,
) {
    let mut path = PathBuilder::stroke(px(width));
    let mut iter = points.into_iter();
    if let Some(first) = iter.next() {
        path.move_to(first);
        for p in iter {
            path.line_to(p);
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, rgb(color));
        }
    }
}

pub fn logo() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |b, _, window, _| {
            for i in 0..3 {
                let at = |x, y| b.origin + point(px(x + 9. * i as f32), px(y));
                let mut path = PathBuilder::fill();
                path.move_to(at(0., 23.));
                path.line_to(at(8., 1.));
                path.line_to(at(15., 1.));
                path.line_to(at(7., 23.));
                path.close();
                window.paint_path(path.build().unwrap(), rgb([0x46acd1, 0x55d5d3, MINT][i]));
            }
        },
    )
    .w(px(34.))
    .h(px(24.))
}

pub fn icon(kind: &str, color: u32) -> impl IntoElement {
    let strokes: &[&[(f32, f32)]] = match kind {
        "load" => &[
            &[
                (2., 7.),
                (2., 4.),
                (8., 4.),
                (10., 6.),
                (17., 6.),
                (17., 9.),
            ],
            &[
                (2., 7.),
                (2., 16.),
                (16., 16.),
                (19., 9.),
                (5., 9.),
                (2., 16.),
            ],
        ],
        "save" => &[
            &[
                (3., 3.),
                (14., 3.),
                (17., 6.),
                (17., 17.),
                (3., 17.),
                (3., 3.),
            ],
            &[(6., 3.), (6., 8.), (13., 8.), (13., 3.)],
            &[(6., 17.), (6., 12.), (14., 12.), (14., 17.)],
        ],
        "check" => &[&[(3., 10.), (8., 15.), (17., 5.)]],
        "down" => &[&[(5., 8.), (10., 13.), (15., 8.)]],
        "revert" => &[
            &[(3., 3.), (3., 9.), (9., 9.)],
            &[
                (3., 9.),
                (7., 5.),
                (12., 4.),
                (16., 6.),
                (18., 10.),
                (17., 14.),
                (14., 17.),
                (9., 17.),
                (6., 15.),
            ],
        ],
        "bolt" => &[&[
            (11., 1.),
            (3., 11.),
            (9., 11.),
            (8., 19.),
            (17., 8.),
            (11., 8.),
            (11., 1.),
        ]],
        "core" => &[
            &[(4., 4.), (16., 4.), (16., 16.), (4., 16.), (4., 4.)],
            &[(7., 7.), (13., 7.), (13., 13.), (7., 13.), (7., 7.)],
            &[(7., 1.), (7., 4.)],
            &[(13., 1.), (13., 4.)],
            &[(7., 16.), (7., 19.)],
            &[(13., 16.), (13., 19.)],
            &[(1., 7.), (4., 7.)],
            &[(1., 13.), (4., 13.)],
            &[(16., 7.), (19., 7.)],
            &[(16., 13.), (19., 13.)],
        ],
        "memory" => &[
            &[(1., 5.), (19., 5.), (19., 15.), (1., 15.), (1., 5.)],
            &[(5., 8.), (5., 12.)],
            &[(10., 8.), (10., 12.)],
            &[(15., 8.), (15., 12.)],
            &[(4., 15.), (4., 18.)],
            &[(8., 15.), (8., 18.)],
            &[(12., 15.), (12., 18.)],
            &[(16., 15.), (16., 18.)],
        ],
        "temp" => &[
            &[
                (7., 12.),
                (7., 5.),
                (8., 3.),
                (10., 2.),
                (12., 3.),
                (13., 5.),
                (13., 12.),
                (14., 14.),
                (13., 17.),
                (10., 18.),
                (7., 17.),
                (6., 14.),
                (7., 12.),
            ],
            &[(10., 8.), (10., 15.)],
        ],
        "load-gpu" => &[&[
            (1., 11.),
            (5., 11.),
            (8., 4.),
            (12., 16.),
            (15., 9.),
            (19., 9.),
        ]],
        _ => &[],
    };
    canvas(
        |_, _, _| (),
        move |b, _, window, _| {
            for stroke in strokes {
                line(
                    window,
                    color,
                    1.55,
                    stroke.iter().map(|(x, y)| b.origin + point(px(*x), px(*y))),
                );
            }
        },
    )
    .size(px(20.))
    .flex_shrink_0()
}

fn polar(n: f32, radius: f32) -> Point<Pixels> {
    let angle = (141. + 2.58 * n).to_radians();
    point(px(angle.cos() * radius), px(angle.sin() * radius))
}

pub fn dial(temp: Option<u32>, target: Option<i64>) -> impl IntoElement {
    let center = point(px(150.), px(146.));
    let meter = canvas(
        |_, _, _| (),
        move |b, _, window, _| {
            let c = b.origin + center;
            for i in 0..=100 {
                let n = i as f32;
                let color = if temp.is_some_and(|t| t >= i) {
                    let t = n / 100.;
                    u32::from(
                        rgb(0x54aef6)
                            .blend(rgb(MINT).alpha((t * 1.6).min(1.)))
                            .blend(rgb(0xffbb60).alpha(((t - 0.7) * 5.).clamp(0., 1.))),
                    ) >> 8
                } else {
                    0x345056
                };
                line(window, color, 3., [c + polar(n, 101.), c + polar(n, 119.)]);
                if i % 5 == 0 {
                    let major = i % 25 == 0;
                    line(
                        window,
                        if major { 0xa8c3c6 } else { 0x597379 },
                        1.2,
                        [
                            c + polar(n, 96.),
                            c + polar(n, if major { 86. } else { 91. }),
                        ],
                    );
                }
            }
            if let Some(n) = target {
                let n = n as f32;
                line(window, PANEL, 7., [c + polar(n, 98.), c + polar(n, 125.)]);
                line(
                    window,
                    0xffc073,
                    3.,
                    [c + polar(n, 98.), c + polar(n, 125.)],
                );
            }
        },
    )
    .absolute()
    .size_full();
    div()
        .relative()
        .w(px(300.))
        .h(px(246.))
        .flex_shrink_0()
        .child(meter)
        .children((0..=100).step_by(25).map(|n| {
            let p = center + polar(n as f32, 135.);
            label(n.to_string(), 12., SUBTLE)
                .absolute()
                .top(p.y - px(9.))
                .left(p.x - px(15.))
                .w(px(30.))
                .text_center()
        }))
        .child(
            div()
                .absolute()
                .top(px(89.))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    row()
                        .gap_1()
                        .child(
                            label(
                                temp.map(|n| n.to_string()).unwrap_or("–".into()),
                                66.,
                                0xf7ffff,
                            )
                            .font_weight(FontWeight::MEDIUM)
                            .line_height(px(78.)),
                        )
                        .child(label("°C", 23., MINT).mt(px(-23.))),
                )
                .child(label("GPU temperature", 14., SUBTLE)),
        )
        .when_some(target, |d, n| {
            d.child(
                row()
                    .absolute()
                    .top(px(218.))
                    .w_full()
                    .justify_center()
                    .gap_2()
                    .child(div().rounded_full().size(px(7.)).bg(rgb(0xffc073)))
                    .child(label(format!("Target {n} °C"), 13., 0xdfe9e9)),
            )
        })
}

pub fn trace(samples: Vec<Option<u32>>, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |b, _, window, _| {
            let lo = samples.iter().flatten().min().copied().unwrap_or(0);
            let hi = samples.iter().flatten().max().copied().unwrap_or(0);
            let step = b.size.width / 39.;
            let mut points = Vec::new();
            for (i, s) in samples.iter().enumerate() {
                if let Some(n) = s {
                    let fraction = if hi == lo {
                        0.5
                    } else {
                        (n - lo) as f32 / (hi - lo) as f32
                    };
                    points.push(
                        b.bottom_right()
                            - point(
                                step * (samples.len() - i - 1) as f32,
                                b.size.height * fraction,
                            ),
                    );
                } else {
                    line(window, color, 1.5, points.drain(..));
                }
            }
            line(window, color, 1.5, points);
        },
    )
    .h(px(20.))
    .flex_1()
}

pub fn theme_icon(dark: bool, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            if dark {
                let at = |i: i32, radius: f32| {
                    let angle = std::f32::consts::TAU * i as f32 / 32.;
                    center + point(px(radius * angle.cos()), px(radius * angle.sin()))
                };
                line(window, color, 1.6, (0..=32).map(|i| at(i, 4.2)));
                for i in (0..32).step_by(4) {
                    line(window, color, 1.6, [at(i, 6.7), at(i, 9.5)]);
                }
            } else {
                let mut moon = PathBuilder::stroke(px(1.6));
                let start = center - point(px(1.), px(8.));
                let end = center + point(px(8.), px(1.));
                moon.move_to(start);
                moon.arc_to(point(px(8.), px(8.)), px(0.), true, false, end);
                moon.arc_to(point(px(7.), px(7.)), px(0.), false, true, start);
                moon.close();
                window.paint_path(moon.build().unwrap(), rgb(color));
            }
        },
    )
    .size(px(20.))
    .flex_shrink_0()
}
