//! Reusable indicator for cancellable background work, with a live tooltip.

use super::theme::Theme;
use gpui::{
    AnyElement, AnyView, App, Bounds, Context, EntityId, Hsla, Pixels, Window, canvas, div, point, prelude::*, px, size,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

pub(super) fn tooltip(
    theme: Theme,
    label: impl Fn() -> String + 'static,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label: Rc<dyn Fn() -> String> = Rc::new(label);
    move |_, cx| {
        let label = label.clone();
        cx.new(|cx: &mut Context<ActivityTooltip>| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            })
            .detach();
            ActivityTooltip { label, theme }
        })
        .into()
    }
}

pub(super) fn ring(color: Hsla) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            dot_ring(bounds, window, color);
            // Schedule one redraw per view so activity in two windows animates independently.
            let view = window.current_view();
            if REDRAW_PENDING.with(|pending| pending.borrow_mut().insert(view)) {
                window
                    .spawn(cx, async move |cx| {
                        cx.background_executor().timer(Duration::from_millis(100)).await;
                        REDRAW_PENDING.with(|pending| pending.borrow_mut().remove(&view));
                        let _ = cx.update(|_, cx| cx.notify(view));
                    })
                    .detach();
            }
        },
    )
    .size(px(16.))
    .flex_none()
    .into_any_element()
}

thread_local! {
    static REDRAW_PENDING: RefCell<HashSet<EntityId>> = RefCell::new(HashSet::new());
}

struct ActivityTooltip {
    label: Rc<dyn Fn() -> String>,
    theme: Theme,
}

impl Render for ActivityTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(px(5.))
            .bg(self.theme.popup)
            .border_1()
            .border_color(self.theme.border)
            .text_color(self.theme.text)
            .text_size(px(12.))
            .shadow_md()
            .flex()
            .flex_col()
            .children((self.label)().lines().map(|line| div().child(line.to_owned())))
    }
}

fn dot_ring(bounds: Bounds<Pixels>, window: &mut Window, color: Hsla) {
    let phase = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
        / 100
        % 8) as usize;
    for i in 0..8 {
        let angle = i as f32 * std::f32::consts::TAU / 8.0;
        let p = point(bounds.origin.x + px(7. + angle.cos() * 5.), bounds.origin.y + px(7. + angle.sin() * 5.));
        let mut color = color;
        color.a *= 0.2 + 0.8 * ((i + 8 - phase) % 8) as f32 / 7.0;
        window.paint_quad(gpui::fill(Bounds::new(p, size(px(2.), px(2.))), color));
    }
}
