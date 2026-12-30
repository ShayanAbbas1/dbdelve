//! Headless GPUI layout comparison. Run with dev/sidebar-benchmark.sh.
#[path = "../src/workspace/sidebar_slide.rs"]
mod sidebar_slide;

use gpui::{prelude::*, *};
use sidebar_slide::SidebarSlide;
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

const WIDTH: f32 = 280.;
const METHODS: [&str; 4] = ["instant", "resize", "clip", "slide"];

struct Scene {
    method: usize,
    closing: bool,
    fraction: f32,
    tree_width: Rc<Cell<f32>>,
    content_x: Rc<Cell<f32>>,
}

fn probe(value: Rc<Cell<f32>>, width: bool) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            value.set(
                if width {
                    bounds.size.width
                } else {
                    bounds.origin.x
                }
                .into(),
            );
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

impl Render for Scene {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let shown = px(WIDTH * self.fraction);
        let mut root = div().size_full().flex().overflow_hidden();
        if self.fraction > 0. {
            let tree = div()
                .relative()
                .flex_none()
                .w(px(WIDTH))
                .h_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(probe(self.tree_width.clone(), true))
                .children((0..30).map(|row| {
                    div()
                        .flex()
                        .h(px(26.))
                        .items_center()
                        .pl(px(12. + (row % 4) as f32 * 12.))
                        .child(div().size(px(14.)).flex_none().bg(rgb(0x4080aa)))
                        .child(div().ml(px(8.)).h(px(12.)).w(px(180.)).bg(rgb(0x888888)))
                        .child(div().size(px(10.)).flex_none().bg(rgb(0x666666)))
                }));
            // Give both alternatives the same protection against clicks during exit.
            let tree = tree.when(self.closing && self.method != 2, |pane| {
                pane.child(div().absolute().inset_0().occlude())
            });
            root = match self.method {
                1 => root.child(tree.w(shown)),
                2 => root.child(sidebar_slide::clipped_tree(
                    tree,
                    px(WIDTH),
                    self.fraction,
                    self.closing,
                )),
                3 => root.child(tree.ml(px(WIDTH) * (self.fraction - 1.))),
                _ => root.child(tree),
            };
        }
        root.child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(probe(self.content_x.clone(), false))
                .children((0..30).map(|_| {
                    div().flex().h(px(26.)).children(
                        (0..10).map(|_| div().flex_1().border_1().border_color(rgb(0x444444))),
                    )
                })),
        )
    }
}

fn main() {
    let mut cx = TestAppContext::single();
    let tree = Rc::new(Cell::new(0.));
    let content = Rc::new(Cell::new(0.));
    let window = cx.open_window(size(px(1280.), px(800.)), |_, _| Scene {
        method: 0,
        closing: false,
        fraction: 1.,
        tree_width: tree.clone(),
        content_x: content.clone(),
    });
    let view = window.root(&mut cx).unwrap();
    println!("round,method,direction,frame,draw_us,tree_width,content_x");
    cx.update_window(window.into(), |_, window, cx| {
        for round in 0..204 {
            for offset in 0..4 {
                let method = (round + offset) % 4;
                for hidden in [true, false] {
                    let start = Instant::now();
                    let slide = SidebarSlide::begin(None, hidden, start);
                    for frame in 1..=11 {
                        if method == 0 && frame < 11 {
                            continue;
                        }
                        let now = start + Duration::from_secs_f64(frame as f64 / 60.);
                        let fraction = slide.sample(now).unwrap_or(if hidden { 0. } else { 1. });
                        view.update(cx, |scene, _| {
                            scene.method = method;
                            scene.closing = hidden;
                            scene.fraction = fraction;
                        });
                        tree.set(0.);
                        content.set(-1.);
                        window.refresh();
                        let before = Instant::now();
                        window.draw(cx).clear(cx);
                        let us = before.elapsed().as_secs_f64() * 1e6;
                        assert!((content.get() - WIDTH * fraction).abs() <= 1.);
                        if round >= 4 {
                            println!(
                                "{round},{},{},{frame},{us:.3},{},{}",
                                METHODS[method],
                                if hidden { "close" } else { "open" },
                                tree.get(),
                                content.get()
                            );
                        }
                    }
                }
            }
        }
    })
    .unwrap();
}
