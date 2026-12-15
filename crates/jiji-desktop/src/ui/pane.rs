//! A fixed-size part of a parent view whose controls can be replayed
//! when only a sibling changes (for example, while scrolling the diff).
use gpui::{
    div, prelude::*, AnyElement, Context, Entity, StyleRefinement, Subscription, WeakEntity, Window,
};

type RenderPane<T> = fn(&mut T, &mut Window, &mut Context<T>) -> AnyElement;

pub struct Pane<T: 'static>(Entity<Content<T>>);

struct Content<T: 'static> {
    owner: WeakEntity<T>,
    render: RenderPane<T>,
    _subscription: Subscription,
}

impl<T: 'static> Pane<T> {
    /// The owner still stores all state and receives the callbacks. Its own
    /// notifications (including changes to model or transient UI state)
    /// must invalidate this pane, in addition to events on its descendants.
    pub fn new(cx: &mut Context<T>, render: RenderPane<T>) -> Self {
        let owner = cx.entity();
        Self(cx.new(|cx| Content {
            owner: owner.downgrade(),
            render,
            _subscription: cx.observe(&owner, |_, _, cx| cx.notify()),
        }))
    }

    /// Provide the same definite bounds as the root of the rendered view.
    pub fn element(&self, size: StyleRefinement, window: &Window, reuse: bool) -> AnyElement {
        // GPUI 0.3 replays hitboxes and tab stops but the accessibility
        // nodes must be built on each frame when the adapter is active.
        if !reuse || window.is_a11y_active() {
            self.0.clone().into_any_element()
        } else {
            self.0
                .clone()
                .cached(size.flex_shrink_0())
                .into_any_element()
        }
    }
}

impl<T: 'static> Render for Content<T> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.owner
            .update(cx, |owner, cx| (self.render)(owner, window, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}
