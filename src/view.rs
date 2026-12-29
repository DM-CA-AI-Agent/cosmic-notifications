//! The notification cards: one layer surface for each stack that has any, sized
//! to the cards in it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use cosmic_gpui::{CosmicTheme, icon, lookup_icon, rgba, rgba_image};
use cosmic_notifications_config::NotificationsConfig;
use cosmic_notifications_util::markup::html_to_spans;
use cosmic_notifications_util::{ActionId, CloseReason, IconSource, Notification};
use cosmic_panel_config::CosmicPanelConfig;
use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, Entity, FontStyle, FontWeight, HighlightStyle, Pixels, Point,
    RenderImage, SharedString, Size, StyledText, Subscription, UnderlineStyle, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, img,
    px, size,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::APP_ID;
use crate::placement;
use crate::state::{Stack, State};
use crate::subscriptions::notifications::{Event, Signal};

const WIDTH: f32 = 300.0;
/// Space between cards, and between the surface and the screen edge.
const GAP: f32 = 8.0;
const ICON: f32 = 16.0;

enum Surface {
    Closed,
    Opening,
    Open(WindowHandle<Cards>),
}

/// The daemon's model: the notifications and the surfaces showing them.
pub struct Daemon {
    state: State,
    signals: UnboundedSender<Signal>,
    panel: CosmicPanelConfig,
    dock: CosmicPanelConfig,
    anchor: Anchor,
    top: Surface,
    overlay: Surface,
    /// Height of the overlay cards, which the top stack moves out from under.
    overlay_height: Pixels,
    /// Icon names already looked up.
    icons: HashMap<String, Option<PathBuf>>,
    /// Raw images already converted for drawing, by notification id.
    images: HashMap<u32, Arc<RenderImage>>,
}

impl Daemon {
    pub fn new(config: NotificationsConfig, signals: UnboundedSender<Signal>) -> Self {
        Self {
            state: State::new(config),
            signals,
            panel: CosmicPanelConfig::default(),
            dock: CosmicPanelConfig::default(),
            anchor: Anchor::TOP,
            top: Surface::Closed,
            overlay: Surface::Closed,
            overlay_height: px(0.),
            icons: HashMap::new(),
            images: HashMap::new(),
        }
    }

    pub fn event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Notification(notification) => {
                let id = notification.id;
                self.images.remove(&id);
                let timeout = self.state.push(notification);
                self.expire_after(id, timeout, cx);
            }
            Event::Replace(notification) => {
                let id = notification.id;
                self.images.remove(&id);
                if let Some(timeout) = self.state.replace(notification) {
                    self.expire_after(id, timeout, cx);
                }
            }
            Event::CloseNotification(id) => self.close(id, CloseReason::CloseNotification),
            Event::AppletActivated { id, action } => {
                // Any open surface will do to ask for the token.
                let window =
                    [&self.overlay, &self.top]
                        .into_iter()
                        .find_map(|surface| match surface {
                            Surface::Open(window) => Some(*window),
                            _ => None,
                        });
                cx.spawn(async move |this, cx| {
                    let receiver = window.and_then(|window| {
                        window
                            .update(cx, |_, window, _| window.request_activation_token())
                            .ok()
                            .flatten()
                    });
                    let token = match receiver {
                        Some(receiver) => receiver.await.ok(),
                        None => None,
                    };
                    this.update(cx, |this, cx| this.activate(id, Some(&action), token, cx))
                })
                .detach();
            }
        }
        self.sync(cx);
    }

    pub fn set_config(&mut self, config: NotificationsConfig, cx: &mut Context<Self>) {
        self.state.set_config(config);
        self.sync(cx);
    }

    pub fn set_panel(&mut self, panel: CosmicPanelConfig, cx: &mut Context<Self>) {
        self.panel = panel;
        self.place(cx);
    }

    pub fn set_dock(&mut self, dock: CosmicPanelConfig, cx: &mut Context<Self>) {
        self.dock = dock;
        self.place(cx);
    }

    /// Moves the surfaces to where the panels now say they belong.
    fn place(&mut self, cx: &mut Context<Self>) {
        let anchor = placement::anchor(&self.panel, &self.dock);
        if anchor == self.anchor {
            return;
        }
        self.anchor = anchor;
        // A surface's edges are fixed when it is made, so open new ones.
        for stack in [Stack::Overlay, Stack::Top] {
            self.close_surface(stack, cx);
        }
        self.sync(cx);
    }

    fn expire_after(
        &mut self,
        id: u32,
        timeout: Option<std::time::Duration>,
        cx: &mut Context<Self>,
    ) {
        let Some(timeout) = timeout else { return };
        let timer = cx.background_executor().timer(timeout);
        cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                this.state.expire(id);
                this.sync(cx);
            })
        })
        .detach();
    }

    fn close(&mut self, id: u32, reason: CloseReason) {
        if self.state.close(id) {
            self.images.remove(&id);
            self.signal(Signal::Closed(id, reason));
        }
    }

    fn signal(&self, signal: Signal) {
        if self.signals.send(signal).is_err() {
            tracing::error!("the notification server has stopped");
        }
    }

    pub fn dismiss(&mut self, id: u32, cx: &mut Context<Self>) {
        self.close(id, CloseReason::Dismissed);
        self.sync(cx);
    }

    /// Tells the sender that its notification was chosen, then dismisses it.
    fn activate(
        &mut self,
        id: u32,
        requested: Option<&ActionId>,
        token: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(action) = self.state.action(id, requested) {
            self.signal(Signal::Activated { token, id, action });
        }
        self.dismiss(id, cx);
    }

    fn surface(&mut self, stack: Stack) -> &mut Surface {
        match stack {
            Stack::Overlay => &mut self.overlay,
            Stack::Top => &mut self.top,
        }
    }

    /// Opens and closes surfaces to match what there is to show.
    fn sync(&mut self, cx: &mut Context<Self>) {
        for stack in [Stack::Overlay, Stack::Top] {
            let wanted = !self.state.visible(stack).is_empty();
            match self.surface(stack) {
                Surface::Closed if wanted => self.open_surface(stack, cx),
                Surface::Open(_) if !wanted => self.close_surface(stack, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    fn close_surface(&mut self, stack: Stack, cx: &mut Context<Self>) {
        if stack == Stack::Overlay {
            self.overlay_height = px(0.);
        }
        if let Surface::Open(window) = std::mem::replace(self.surface(stack), Surface::Closed) {
            // Deferred, as this can run while the surface is being updated.
            cx.defer(move |cx| {
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .ok();
            });
        }
    }

    fn open_surface(&mut self, stack: Stack, cx: &mut Context<Self>) {
        *self.surface(stack) = Surface::Opening;
        let anchor = self.anchor;
        let margin = px(GAP);
        let options = WindowOptions {
            titlebar: None,
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(px(WIDTH), px(1.)),
            })),
            app_id: Some(APP_ID.to_string()),
            window_background: WindowBackgroundAppearance::Transparent,
            focus: false,
            kind: WindowKind::LayerShell(LayerShellOptions {
                namespace: "notifications".to_string(),
                layer: match stack {
                    Stack::Overlay => Layer::Overlay,
                    Stack::Top => Layer::Top,
                },
                anchor,
                margin: Some((margin, margin, margin, margin)),
                keyboard_interactivity: KeyboardInteractivity::None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let daemon = cx.entity();
        cx.defer(move |cx: &mut App| {
            let weak = daemon.downgrade();
            let root = daemon.clone();
            let opening = cx.open_window(options, move |_, cx| {
                cx.new(|cx| Cards::new(root, stack, cx))
            });
            cx.spawn(async move |cx| {
                let window = opening.await;
                weak.update(cx, |this, cx| {
                    match window {
                        Ok(window) if this.anchor == anchor => {
                            *this.surface(stack) = Surface::Open(window);
                        }
                        Ok(window) => {
                            // The panel moved while this was opening.
                            window
                                .update(cx, |_, window, _| window.remove_window())
                                .ok();
                            *this.surface(stack) = Surface::Closed;
                        }
                        Err(error) => {
                            tracing::error!(%error, "could not open a notification surface");
                            *this.surface(stack) = Surface::Closed;
                            return;
                        }
                    }
                    this.sync(cx);
                })
            })
            .detach();
        });
    }

    fn icon(&mut self, notification: &Notification, color: gpui::Rgba) -> Option<AnyElement> {
        let path = match notification.icon_source()? {
            IconSource::Rgba {
                width,
                height,
                data,
            } => {
                let image = match self.images.get(&notification.id) {
                    Some(image) => image.clone(),
                    None => {
                        let image = rgba_image(width, height, data)?;
                        self.images.insert(notification.id, image.clone());
                        image
                    }
                };
                return Some(img(image).size(px(ICON)).flex_none().into_any_element());
            }
            IconSource::Path(path) => path,
            IconSource::Name(name) => self
                .icons
                .entry(name.to_string())
                .or_insert_with(|| lookup_icon(name))
                .clone()?,
        };
        Some(icon(path, px(ICON), color))
    }

    fn close_icon(&mut self, color: gpui::Rgba) -> AnyElement {
        let path = self
            .icons
            .entry("window-close-symbolic".to_string())
            .or_insert_with(|| lookup_icon("window-close-symbolic"))
            .clone();
        match path {
            Some(path) => icon(path, px(ICON), color),
            None => div().child("×").into_any_element(),
        }
    }
}

/// The root of one surface.
struct Cards {
    daemon: Entity<Daemon>,
    stack: Stack,
    /// What the surface was last sized to, to avoid asking again.
    fitted: Vec<Bounds<Pixels>>,
    _daemon: Subscription,
}

impl Cards {
    fn new(daemon: Entity<Daemon>, stack: Stack, cx: &mut Context<Self>) -> Self {
        let _daemon = cx.observe(&daemon, |_, _, cx| cx.notify());
        Self {
            daemon,
            stack,
            fitted: Vec::new(),
            _daemon,
        }
    }

    /// Sizes the surface to its cards, and lets clicks between them through.
    fn fit(&mut self, cards: Vec<Bounds<Pixels>>, offset: Pixels, window: &mut Window) {
        if cards == self.fitted && window.viewport_size().height > px(1.) {
            return;
        }
        let Some(top) = cards.iter().map(Bounds::top).reduce(Pixels::min) else {
            return;
        };
        let bottom = cards.iter().map(Bounds::bottom).fold(top, Pixels::max);
        let height = bottom - top + offset;
        self.fitted = cards;
        let daemon = self.daemon.clone();
        let stack = self.stack;
        window.on_next_frame(move |window, cx| {
            let wanted: Size<Pixels> = size(px(WIDTH), height);
            if window.viewport_size() != wanted {
                window.resize(wanted);
            }
            daemon.update(cx, |daemon, cx| {
                if stack == Stack::Overlay && daemon.overlay_height != height {
                    daemon.overlay_height = height;
                    cx.notify();
                }
            });
            window.refresh();
        });
    }

    fn card(
        &mut self,
        notification: Notification,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = notification.id;
        let theme = CosmicTheme::get(cx);
        let background = theme.background(false);
        let fill = rgba(background.base);
        let text = rgba(background.on);
        let border = rgba(theme.bg_divider());
        let link = rgba(theme.accent_text_color());
        let hover = rgba(theme.text_button.hover);
        let radius = px(theme.radius_s()[0]);

        let (icon, close) = self.daemon.update(cx, |daemon, _| {
            (daemon.icon(&notification, text), daemon.close_icon(text))
        });
        let (body, styles) = body(&notification.body, link);
        let app_name: SharedString = first_line(&notification.app_name);

        div()
            .id(("notification", id as u64))
            .flex_none()
            .w(px(WIDTH))
            .flex()
            .flex_col()
            .gap(px(4.))
            .p(px(12.))
            .rounded(radius)
            .bg(fill)
            .border_1()
            .border_color(border)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                let receiver = window.request_activation_token();
                let daemon: WeakEntity<Daemon> = this.daemon.downgrade();
                cx.spawn(async move |_, cx| {
                    let token = match receiver {
                        Some(receiver) => receiver.await.ok(),
                        None => None,
                    };
                    daemon.update(cx, |daemon, cx| daemon.activate(id, None, token, cx))
                })
                .detach();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .children(icon)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .child(app_name),
                    )
                    .child(
                        div()
                            .id(("close", id as u64))
                            .flex_none()
                            .rounded(radius)
                            .hover(|style| style.bg(hover))
                            .child(close)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.daemon.update(cx, |daemon, cx| daemon.dismiss(id, cx));
                            })),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_sm()
                    .child(first_line(&notification.summary)),
            )
            .when(!body.is_empty(), |card| {
                card.child(
                    div()
                        .line_clamp(4)
                        .text_ellipsis()
                        .text_xs()
                        .child(StyledText::new(body).with_highlights(styles)),
                )
            })
    }
}

fn first_line(text: &str) -> SharedString {
    text.lines().next().unwrap_or_default().to_string().into()
}

/// The body's text, and the styles of the runs in it that have any.
fn body(markup: &str, link: gpui::Rgba) -> (String, Vec<(std::ops::Range<usize>, HighlightStyle)>) {
    let mut text = String::new();
    let mut styles = Vec::new();
    for span in html_to_spans(markup) {
        let start = text.len();
        text.push_str(&span.text);
        let format = span.format;
        if format == Default::default() || start == text.len() {
            continue;
        }
        styles.push((
            start..text.len(),
            HighlightStyle {
                color: format.link.then(|| link.into()),
                font_weight: format.bold.then_some(FontWeight::BOLD),
                font_style: format.italic.then_some(FontStyle::Italic),
                underline: (format.underline || format.link).then(|| UnderlineStyle {
                    thickness: px(1.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
    }
    (text, styles)
}

impl Render for Cards {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let daemon = self.daemon.read(cx);
        let notifications: Vec<Notification> = daemon
            .state
            .visible(self.stack)
            .into_iter()
            .cloned()
            .collect();
        let from_bottom = daemon.anchor.contains(Anchor::BOTTOM);
        // The overlay stack is drawn above this one, at the same edge.
        let offset = if self.stack == Stack::Top && daemon.overlay_height > px(0.) {
            daemon.overlay_height + px(GAP)
        } else {
            px(0.)
        };
        let cards: Vec<_> = notifications
            .into_iter()
            .map(|notification| self.card(notification, cx))
            .collect();
        let theme = CosmicTheme::get(cx);
        let text = rgba(theme.on_bg_color());
        let this = cx.weak_entity();

        div()
            .size_full()
            .flex()
            // The first card is the one nearest the screen edge.
            .map(|root| {
                if from_bottom {
                    root.flex_col_reverse().pb(offset)
                } else {
                    root.flex_col().pt(offset)
                }
            })
            .gap(px(GAP))
            .font_family(CosmicTheme::font_family(cx))
            .text_color(text)
            .on_children_prepainted(move |bounds, window, cx| {
                window.set_input_region(Some(&bounds));
                this.update(cx, |this, _| this.fit(bounds, offset, window))
                    .ok();
            })
            .children(cards)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use gpui::TestAppContext;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    fn notification(id: u32) -> Notification {
        Notification {
            id,
            app_name: "test".into(),
            app_icon: String::new(),
            summary: "summary".into(),
            body: String::new(),
            actions: vec![(ActionId::Default, String::new())],
            hints: Vec::new(),
            expire_timeout: 0,
            time: SystemTime::now(),
        }
    }

    #[gpui::test]
    fn the_sender_hears_of_each_close_once_with_its_reason(cx: &mut TestAppContext) {
        cx.update(|cx| CosmicTheme::set_mode(cosmic_gpui::Mode::Dark, cx));
        let (signals, mut sent) = unbounded_channel();
        let daemon = cx.new(|_| Daemon::new(NotificationsConfig::default(), signals));
        daemon.update(cx, |daemon, cx| {
            for id in 1..=2 {
                daemon.event(Event::Notification(notification(id)), cx);
            }
        });
        cx.run_until_parked();

        daemon.update(cx, |daemon, cx| {
            daemon.event(Event::CloseNotification(1), cx);
            daemon.event(Event::CloseNotification(1), cx);
            daemon.activate(2, None, Some("token".into()), cx);
        });
        cx.advance_clock(Duration::from_secs(10));
        cx.run_until_parked();

        let sent: Vec<Signal> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(
            sent,
            [
                Signal::Closed(1, CloseReason::CloseNotification),
                Signal::Activated {
                    token: Some("token".into()),
                    id: 2,
                    action: "default".into()
                },
                Signal::Closed(2, CloseReason::Dismissed),
            ]
        );
    }

    #[test]
    fn markup_becomes_styled_ranges() {
        let link = gpui::rgb(0x0000ff);
        let (text, styles) = body("é <b>bold</b> <a href=\"x\">link</a>", link);
        assert_eq!(text, "é bold link");
        assert_eq!(styles.len(), 2);
        assert_eq!(&text[styles[0].0.clone()], "bold");
        assert_eq!(styles[0].1.font_weight, Some(FontWeight::BOLD));
        assert_eq!(&text[styles[1].0.clone()], "link");
        assert!(styles[1].1.underline.is_some());
    }
}
