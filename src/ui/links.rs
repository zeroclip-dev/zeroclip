//! The Shared links screen: every clip shared to Litterbox (or Catbox), whether its link still
//! works, and Copy / Open / Remove for each. The clock says when a link expires; while the screen
//! is open each live-looking link is also asked of the server (a HEAD request) once a minute,
//! because Litterbox can drop a file early. Results are kept in memory only.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement,
    Render, StatefulInteractiveElement as _, Styled, WeakEntity, Window, div, px, rgb,
};
use zc_destinations::litterbox::{self, LinkCheck};

use super::clips::age;
use super::components::button::{button_icon, button_icon_disabled};
use super::icons::icon;
use super::theme;
use crate::app::{NoticeLevel, Tab, ZeroClipApp};
use crate::share_links::{LinkState, SharedLink, now_secs, remaining_label};

/// How long Copy link shows "Copied" before resetting.
const COPIED_DURATION: Duration = Duration::from_millis(1_800);
/// Server checks run this often while the screen is the active tab.
const POLL_EVERY: Duration = Duration::from_secs(60);
/// A link checked more recently than this is skipped.
const RECHECK_AFTER: Duration = Duration::from_secs(50);
/// At most this many checks (curl processes) at once.
const MAX_CHECKS: usize = 8;

/// The Shared links screen.
pub struct LinksView {
    app: WeakEntity<ZeroClipApp>,
    /// Last server answer per URL, and when it came.
    checks: HashMap<String, (LinkCheck, Instant)>,
    /// URLs with a check running.
    in_flight: HashSet<String>,
    /// Bumped on every [`Self::open`]; an older poll loop sees the change and stops.
    poll_gen: u64,
    /// The link whose Copy button was last clicked, for the "Copied" feedback.
    copied: Option<(String, Instant)>,
}

impl LinksView {
    pub fn new(app: WeakEntity<ZeroClipApp>) -> Self {
        Self { app, checks: HashMap::new(), in_flight: HashSet::new(), poll_gen: 0, copied: None }
    }

    /// Called when the screen is shown: checks the links now, then every minute until the user
    /// leaves the tab.
    pub fn open(&mut self, cx: &mut Context<Self>) {
        self.poll_gen += 1;
        let generation = self.poll_gen;
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                let keep = this.update(cx, |this, cx| {
                    if this.poll_gen != generation || !this.is_active(cx) {
                        return false;
                    }
                    this.run_checks(cx);
                    true
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
                cx.background_executor().timer(POLL_EVERY).await;
            }
        })
        .detach();
    }

    fn is_active(&self, cx: &Context<Self>) -> bool {
        self.app.upgrade().is_some_and(|app| app.read(cx).tab == Tab::Links)
    }

    /// Starts a check for each link the clock calls live, skipping recent ones, within the cap.
    fn run_checks(&mut self, cx: &mut Context<Self>) {
        cx.notify(); // the countdown labels move on
        let Some(app) = self.app.upgrade() else { return };
        let now = now_secs();
        let due: Vec<String> = app
            .read(cx)
            .share_links
            .links
            .iter()
            .filter(|l| l.state(now).is_live())
            .filter(|l| !self.in_flight.contains(&l.url))
            .filter(|l| self.checks.get(&l.url).is_none_or(|(_, at)| at.elapsed() >= RECHECK_AFTER))
            .map(|l| l.url.clone())
            .take(MAX_CHECKS.saturating_sub(self.in_flight.len()))
            .collect();
        for url in due {
            self.in_flight.insert(url.clone());
            cx.spawn(async move |this, cx| {
                let probe = url.clone();
                let result =
                    cx.background_executor().spawn(async move { litterbox::check(&probe) }).await;
                let _ = this.update(cx, |this, cx| {
                    this.in_flight.remove(&url);
                    this.checks.insert(url, (result, Instant::now()));
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// The clock's state, overridden to expired when the server said the file is gone.
    fn state(&self, link: &SharedLink, now: u64) -> LinkState {
        match self.checks.get(&link.url) {
            Some((LinkCheck::Gone, _)) => LinkState::Expired,
            _ => link.state(now),
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        let _ = self.app.update(cx, |app, cx| {
            app.tab = Tab::Clips;
            cx.notify();
        });
    }

    fn copy(&mut self, url: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
        let now = Instant::now();
        self.copied = Some((url, now));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied.as_ref().is_some_and(|(_, at)| *at == now) {
                    this.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn open_in_browser(&self, url: &str, cx: &mut Context<Self>) {
        if let Err(error) = zc_win::shell::open_url(url) {
            let _ = self.app.update(cx, |app, cx| {
                app.notify(NoticeLevel::Error, format!("Couldn't open the link: {error}"));
                cx.notify();
            });
        }
    }

    fn remove(&mut self, url: &str, cx: &mut Context<Self>) {
        self.checks.remove(url);
        let _ = self.app.update(cx, |app, cx| {
            app.share_links.remove(url);
            app.save_share_links();
            cx.notify();
        });
        cx.notify();
    }

    /// Removes every link that is expired by the clock or reported gone by the server.
    fn clear_expired(&mut self, cx: &mut Context<Self>) {
        let gone: Vec<String> = self
            .checks
            .iter()
            .filter(|(_, (check, _))| *check == LinkCheck::Gone)
            .map(|(url, _)| url.clone())
            .collect();
        let _ = self.app.update(cx, |app, cx| {
            for url in &gone {
                app.share_links.remove(url);
            }
            app.share_links.clear_expired(now_secs());
            app.save_share_links();
            cx.notify();
        });
        self.checks.retain(|_, (check, _)| *check != LinkCheck::Gone);
        cx.notify();
    }
}

impl Render for LinksView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let links = self.app.upgrade().map(|app| app.read(cx).share_links.links.clone());
        let links = links.unwrap_or_default();
        let now = now_secs();
        let checking = !self.in_flight.is_empty();
        let has_expired =
            links.iter().any(|link| matches!(self.state(link, now), LinkState::Expired));

        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .bg(rgb(theme::BG))
            .border_b_1()
            .border_color(rgb(theme::BORDER_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(icon("link", theme::MUTED_FG))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(theme::TEXT_HEADING))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::FG))
                                    .child("Shared links"),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(theme::TEXT_CAPTION))
                                    .line_height(px(16.))
                                    .text_color(rgb(theme::MUTED_FG))
                                    .child("Links last 3 days; backup links (Catbox) never expire"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .when(checking, |d| {
                        d.child(
                            div()
                                .text_size(px(theme::TEXT_CAPTION))
                                .text_color(rgb(theme::MUTED_FG))
                                .child("Checking\u{2026}"),
                        )
                    })
                    .child(if has_expired {
                        button_icon("links-clear", "trash-2", "Clear expired")
                            .flex_none()
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, cx| this.clear_expired(cx)))
                    } else {
                        button_icon_disabled("links-clear", "trash-2", "Clear expired")
                            .flex_none()
                            .whitespace_nowrap()
                    })
                    .child(
                        button_icon("links-close", "x", "Close")
                            .flex_none()
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
            );

        let body = if links.is_empty() {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .child(icon("link", theme::TEXT_DIM).size(px(32.)))
                .child(theme::section_heading("No shared links yet"))
                .child(theme::caption("Right-click a clip and choose Share link."))
                .into_any_element()
        } else {
            let rows: Vec<_> = links
                .iter()
                .enumerate()
                .map(|(idx, link)| {
                    let state = self.state(link, now);
                    let live = state.is_live();
                    let copied = self.copied.as_ref().is_some_and(|(url, at)| {
                        *url == link.url && at.elapsed() < COPIED_DURATION
                    });
                    let (dot, status_color, status) = match state {
                        LinkState::Live { remaining_secs } => (
                            theme::BRAND,
                            theme::BRAND,
                            format!("Live \u{b7} {}", remaining_label(remaining_secs)),
                        ),
                        LinkState::Permanent => {
                            (theme::BRAND, theme::BRAND, "Live \u{b7} never expires".to_owned())
                        }
                        LinkState::Expired => {
                            (theme::TEXT_DIM, theme::MUTED_FG, "Expired".to_owned())
                        }
                    };
                    let shared = age(UNIX_EPOCH + Duration::from_secs(link.shared_at));

                    let info = div()
                        .flex_1()
                        .min_w(px(180.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .when(!live, |d| d.opacity(0.55))
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(theme::TEXT_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::FG))
                                .child(link.name.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .text_size(px(theme::TEXT_CAPTION))
                                .child(div().size(px(6.)).flex_none().rounded_full().bg(rgb(dot)))
                                .child(div().text_color(rgb(status_color)).child(status))
                                .child(
                                    div()
                                        .text_color(rgb(theme::MUTED_FG))
                                        .child(format!("\u{b7} Shared {shared}")),
                                ),
                        )
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(theme::TEXT_CAPTION))
                                .text_color(rgb(theme::MUTED_FG))
                                .child(link.url.clone()),
                        );

                    let copy_btn = if live {
                        let url = link.url.clone();
                        let (glyph, label) =
                            if copied { ("check", "Copied") } else { ("copy", "Copy link") };
                        button_icon(("link-copy", idx), glyph, label)
                            .h(px(28.))
                            .flex_none()
                            .whitespace_nowrap()
                            .when(copied, |d| {
                                d.bg(rgb(theme::BRAND_SOFT)).border_color(rgb(theme::BRAND_BORDER))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.copy(url.clone(), cx)))
                    } else {
                        button_icon_disabled(("link-copy", idx), "copy", "Copy link")
                            .h(px(28.))
                            .flex_none()
                            .whitespace_nowrap()
                    };
                    let open_btn = if live {
                        let url = link.url.clone();
                        button_icon(("link-open", idx), "link", "Open")
                            .h(px(28.))
                            .flex_none()
                            .whitespace_nowrap()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_in_browser(&url, cx);
                            }))
                    } else {
                        button_icon_disabled(("link-open", idx), "link", "Open")
                            .h(px(28.))
                            .flex_none()
                            .whitespace_nowrap()
                    };
                    let url = link.url.clone();
                    let remove_btn = button_icon(("link-remove", idx), "x", "Remove")
                        .h(px(28.))
                        .flex_none()
                        .whitespace_nowrap()
                        .on_click(cx.listener(move |this, _, _, cx| this.remove(&url, cx)));

                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .rounded(px(theme::RADIUS_MD))
                        .bg(rgb(theme::CARD))
                        .border_1()
                        .border_color(rgb(theme::BORDER))
                        .child(info)
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(copy_btn)
                                .child(open_btn)
                                .child(remove_btn),
                        )
                })
                .collect();
            div()
                .id("links-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .children(rows)
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG))
            .overflow_hidden()
            .child(header)
            .child(body)
    }
}
