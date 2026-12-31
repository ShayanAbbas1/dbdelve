//! Widgets belong to the canvas. The VM supplies only declarations and
//! values. In particular, changing the selection must not replace focus.
use super::*;
use gpui::{KeyDownEvent, RenderOnce, WeakEntity};
use gpui_component::{
    select::{Select, SelectEvent, SelectState},
    slider::{Slider, SliderEvent, SliderState, SliderValue},
    switch::Switch,
};
use visual::controls::{Kind as ControlKind, Setting};

pub(super) struct Widget {
    id: usize,
    focus: FocusHandle,
    slider: Option<Entity<SliderState>>,
}

// The component uses f32 positions and rounds relative to zero. Keep the
// script's f64 domain (and its step origin) independent of the thumb.
#[derive(Clone, Copy)]
struct Scale {
    min: f64,
    max: f64,
    step: f64,
}

impl Scale {
    fn position(self, value: f64) -> f32 {
        let span = self.max - self.min;
        let fraction = if span.is_finite() {
            (value - self.min) / span
        } else {
            (value / 2. - self.min / 2.) / (self.max / 2. - self.min / 2.)
        };
        fraction.clamp(0., 1.) as f32
    }

    fn increment(self) -> f32 {
        let span = self.max - self.min;
        let step = if span.is_finite() {
            self.step / span
        } else {
            (self.step / 2.) / (self.max / 2. - self.min / 2.)
        };
        (step as f32).clamp(f32::EPSILON, 1.)
    }

    fn snap(self, value: f64) -> f64 {
        let ticks = ((value - self.min) / self.step).round();
        let snapped = ticks.mul_add(self.step, self.min);
        if snapped.is_finite() { snapped } else { value }.clamp(self.min, self.max)
    }

    fn at(self, position: f32) -> f64 {
        let t = f64::from(position.clamp(0., 1.));
        self.snap((1. - t) * self.min + t * self.max)
    }

    fn key(self, value: f64, key: &str) -> Option<f64> {
        match key {
            "left" | "down" => Some(self.snap(value - self.step)),
            "right" | "up" => Some(self.snap(value + self.step)),
            "home" => Some(self.min),
            "end" => Some(self.max),
            _ => None,
        }
    }
}

impl Canvas {
    pub(super) fn mount_controls(&mut self, cx: &mut Context<Workspace>) {
        let program = &mut self.program;
        program
            .widgets
            .resize_with(program.controls.len(), || Widget {
                id: edits::next_id() as usize,
                focus: cx.focus_handle().tab_stop(true),
                slider: None,
            });
        for (spec, widget) in program.controls.iter().zip(&mut program.widgets) {
            let (ControlKind::Slider { min, max, step, .. }, Setting::Slider(value)) =
                (&spec.kind, &spec.value)
            else {
                continue;
            };
            let scale = Scale {
                min: *min,
                max: *max,
                step: *step,
            };
            let position = scale.position(*value);
            if let Some(slider) = &widget.slider
                && (program.dragging
                    || (slider.read(cx).value() == SliderValue::Single(position)
                        && slider.read(cx).step_value() == scale.increment()))
            {
                continue;
            }
            let slider = cx.new(|_| {
                SliderState::new()
                    .max(1.)
                    .step(scale.increment())
                    .default_value(position)
            });
            let id = widget.id;
            cx.subscribe(&slider, move |w, slider, event, cx| {
                let (position, release) = match event {
                    SliderEvent::Change(v) => (v.end(), false),
                    SliderEvent::Release(v) => (v.end(), true),
                };
                w.move_control_slider(id, &slider, position, release, cx);
            })
            .detach();
            // Accessibility increments notify without emitting a drag event.
            cx.observe(&slider, move |w, slider, cx| {
                if let Some(canvas) = w.board().and_then(|s| s.canvas.as_ref())
                    && !canvas.program.dragging
                {
                    let position = slider.read(cx).value().end();
                    w.move_control_slider(id, &slider, position, true, cx);
                }
            })
            .detach();
            widget.slider = Some(slider);
        }
    }

    pub(super) fn control_elements(
        &self,
        busy: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> Vec<AnyElement> {
        self.program
            .controls
            .iter()
            .zip(&self.program.widgets)
            .enumerate()
            .map(|(i, (spec, widget))| {
                let id = widget.id;
                let label = spec.label.clone();
                let mut group = strip()
                    .min_w_0()
                    .max_w_full()
                    .flex_wrap()
                    .id(("board-control", id))
                    .debug_selector(move || format!("board-control-{i}"));
                if let Setting::Toggle(checked) = spec.value {
                    return group
                        .child(
                            Switch::new(("board-toggle", id))
                                .label(label.clone())
                                .accessibility_label(label)
                                .disabled(busy)
                                .checked(checked)
                                .on_change(cx.listener(move |w, v, _, cx| {
                                    w.set_board_control(id, Setting::Toggle(*v), true, cx)
                                })),
                        )
                        .into_any_element();
                }
                group = group.child(
                    line(label.clone())
                        .max_w(px(136.))
                        .font_weight(FontWeight::MEDIUM),
                );
                match (&spec.kind, &spec.value) {
                    (ControlKind::Select { options, .. }, Setting::Select(value)) => {
                        group = group.child(Picker {
                            id,
                            label,
                            options: options.clone(),
                            value: value.clone(),
                            busy,
                            workspace: cx.weak_entity(),
                        });
                    }
                    (ControlKind::Slider { min, max, step, .. }, Setting::Slider(value)) => {
                        let scale = Scale {
                            min: *min,
                            max: *max,
                            step: *step,
                        };
                        let value = *value;
                        if let Some(slider) = &widget.slider {
                            let focus = widget.focus.clone();
                            group = group.child(
                                strip()
                                    .gap(px(10.))
                                    .px(px(8.))
                                    .rounded(px(5.))
                                    .h(px(Control::Standard.height()))
                                    .border_1()
                                    .border_color(gpui::transparent_black())
                                    .id(("board-slider", id))
                                    .track_focus(&focus)
                                    .tab_stop(!busy)
                                    .focus_visible(move |s| s.border_color(t.accent))
                                    .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                                        if !busy {
                                            focus.focus(window, cx);
                                        }
                                    })
                                    .on_key_down(cx.listener(
                                        move |w, event: &KeyDownEvent, _, cx| {
                                            if !busy
                                                && !event.keystroke.modifiers.modified()
                                                && let Some(next) =
                                                    scale.key(value, &event.keystroke.key)
                                            {
                                                cx.stop_propagation();
                                                w.set_board_control(
                                                    id,
                                                    Setting::Slider(next),
                                                    true,
                                                    cx,
                                                );
                                            }
                                        },
                                    ))
                                    .child(
                                        div()
                                            .w(px(116.))
                                            .debug_selector(move || format!("board-slider-{i}"))
                                            .child(
                                                Slider::new(slider)
                                                    .disabled(busy)
                                                    .bg(t.accent)
                                                    .accessibility_label(format!(
                                                        "{label}, {value}"
                                                    )),
                                            ),
                                    )
                                    .child(
                                        line(value.to_string())
                                            .max_w(px(80.))
                                            .text_color(t.text_muted),
                                    ),
                            );
                        }
                    }
                    _ => {}
                }
                group.into_any_element()
            })
            .collect()
    }
}

impl Workspace {
    fn move_control_slider(
        &mut self,
        id: usize,
        slider: &Entity<SliderState>,
        position: f32,
        release: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(canvas) = self.board().and_then(|s| s.canvas.as_ref()) else {
            return;
        };
        let Some(i) = canvas
            .program
            .widgets
            .iter()
            .position(|w| w.id == id && w.slider.as_ref() == Some(slider))
        else {
            return;
        };
        let ControlKind::Slider { min, max, step, .. } = canvas.program.controls[i].kind else {
            return;
        };
        let value = Scale { min, max, step }.at(position);
        self.set_board_control(id, Setting::Slider(value), release, cx);
    }

    fn set_board_control(
        &mut self,
        id: usize,
        value: Setting,
        commit: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(studio) = self
            .board_mut()
            .filter(|s| s.page == Page::View && s.pending.is_none() && !s.edits.pending())
        else {
            return;
        };
        let Some(canvas) = studio.canvas.as_mut() else {
            return;
        };
        let Some(i) = canvas.program.widgets.iter().position(|w| w.id == id) else {
            return;
        };
        let spec = &mut canvas.program.controls[i];
        let changed = spec.value != value;
        if !(changed || commit && canvas.program.dragging) || !spec.kind.accepts(&value) {
            return;
        }
        canvas.program.dragging = !commit;
        canvas.program.resetting = false;
        spec.value = value;
        if commit {
            canvas.remember_filters();
        }
        if changed {
            canvas.recompute();
        } else if canvas.program.ready() {
            canvas.start_entrance(false);
        }
        studio.feedback = None;
        studio.mount_range(cx);
        cx.notify();
    }
}

// SelectState needs a window. Reconcile its items on the existing entity so
// a filter can change the options without dropping keyboard focus.
#[derive(IntoElement)]
struct Picker {
    workspace: WeakEntity<Workspace>,
    id: usize,
    label: String,
    options: Vec<String>,
    value: String,
    busy: bool,
}

struct PickerState {
    options: Vec<String>,
    select: Entity<SelectState<Vec<String>>>,
}

impl RenderOnce for Picker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.id;
        let state = window.use_keyed_state(("board-picker", id), cx, |window, cx| {
            let select = cx.new(|cx| {
                SelectState::new(self.options.clone(), None, window, cx).searchable(false)
            });
            let workspace = self.workspace;
            cx.subscribe(&select, move |_, _, event, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    _ = workspace.update(cx, |w, cx| {
                        w.set_board_control(id, Setting::Select(value.clone()), true, cx)
                    });
                }
            })
            .detach();
            PickerState {
                options: self.options.clone(),
                select,
            }
        });
        let select = state.read(cx).select.clone();
        if state.read(cx).options != self.options {
            select.update(cx, |s, cx| s.set_items(self.options.clone(), window, cx));
            state.update(cx, |s, _| s.options = self.options);
        }
        // Back may have restored a choice from a different set of rows.
        // Wait for its options instead of repeatedly clearing the selection.
        if select.read(cx).selected_value() != Some(&self.value)
            && state.read(cx).options.contains(&self.value)
        {
            select.update(cx, |s, cx| s.set_selected_value(&self.value, window, cx));
        }
        div().w(px(148.)).max_w_full().child(
            Select::new(&select)
                .accessibility_label(self.label)
                .cleanable(false)
                .disabled(self.busy),
        )
    }
}

#[cfg(test)]
impl Studio {
    pub(in crate::workspace) fn control_value(&self, index: usize) -> Setting {
        self.canvas.as_ref().unwrap().program.controls[index]
            .value
            .clone()
    }

    pub(in crate::workspace) fn control_slider(&self) -> (FocusHandle, Entity<SliderState>, usize) {
        let program = &self.canvas.as_ref().unwrap().program;
        let slider = program.widgets.iter().find(|w| w.slider.is_some()).unwrap();
        (
            slider.focus.clone(),
            slider.slider.clone().unwrap(),
            program.runs,
        )
    }
}
