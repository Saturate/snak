//! The dialog that shows the report before it goes anywhere: the log is an
//! editable field, and what it holds when the user saves is what the zip gets.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Textarea, TextareaState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    DEMO_LOG, Environment, REPORT_FILE, Screenshot, Scrubber, bundle, created_now, issue_url,
    read_log_end, report_text, scrubbed_tail, zip_name,
};

const LOG_ROWS: usize = 14;
const NO_LOG: &str = "(no log file yet)";

pub struct ReportDialog {
    env: Environment,
    created: String,
    log: Entity<TextareaState>,
    loading: bool,
    screenshot: Option<Arc<Screenshot>>,
    status: Option<(SharedString, bool)>,
    busy: bool,
}

impl ReportDialog {
    /// Opens the dialog. In the demo it shows [`DEMO_LOG`] instead of the
    /// user's own log.
    pub fn open(scrubber: Scrubber, demo: bool, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| Self::new(scrubber, demo, window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title("Report a bug")
                .w(px(720.))
                .content(move |content, _, _| content.child(view.clone()))
        });
    }

    fn new(scrubber: Scrubber, demo: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let log = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(LOG_ROWS)
                .soft_wrap(true)
                .placeholder("Reading the log…")
        });
        let target = log.clone();
        cx.spawn_in(window, async move |this, cx| {
            let scrubbed = cx
                .background_executor()
                .spawn(async move {
                    let raw = if demo {
                        Some(DEMO_LOG.to_string())
                    } else {
                        crate::log::path().and_then(|path| read_log_end(&path))
                    };
                    match raw {
                        Some(raw) => scrubbed_tail(&raw, &scrubber),
                        None => NO_LOG.to_string(),
                    }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                target.update(cx, |state, cx| state.set_value(scrubbed, window, cx));
                this.loading = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
        Self {
            env: Environment::current(),
            created: created_now(),
            log,
            loading: true,
            screenshot: None,
            status: None,
            busy: false,
        }
    }

    fn report(&self) -> String {
        report_text(&self.env, &self.created, self.screenshot.as_deref())
    }

    fn set_status(&mut self, text: impl Into<SharedString>, error: bool, cx: &mut Context<Self>) {
        self.status = Some((text.into(), error));
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let log = self.log.read(cx).value().to_string();
        let text = format!("{}\n{log}\n", self.report());
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_status("Copied. Paste it into the issue's log field.", false, cx);
    }

    fn pick_screenshot(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Attach".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let loaded = cx
                .background_executor()
                .spawn(async move { Screenshot::read(&path) })
                .await;
            this.update(cx, |this, cx| match loaded {
                Ok(shot) => {
                    this.screenshot = Some(Arc::new(shot));
                    this.status = None;
                    cx.notify();
                }
                Err(reason) => this.set_status(reason, true, cx),
            })
            .ok();
        })
        .detach();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let log = self.log.read(cx).value().to_string();
        let report = self.report();
        let screenshot = self.screenshot.clone();
        let name = zip_name(&chrono::Local::now().format("%Y%m%d-%H%M%S").to_string());
        let folder = save_folder();
        let chosen = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                this.update(cx, |this, cx| {
                    this.busy = false;
                    cx.notify();
                })
                .ok();
                return;
            };
            let target = path.clone();
            let written = cx
                .background_executor()
                .spawn(async move {
                    let bytes = bundle(&report, &log, screenshot.as_deref());
                    write_private(&target, &bytes)
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match written {
                    Ok(()) => {
                        cx.reveal_path(&path);
                        let file = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        this.set_status(
                            format!("Saved {file}. Drag it into the GitHub issue."),
                            false,
                            cx,
                        );
                    }
                    Err(e) => {
                        tracing::warn!(kind = ?e.kind(), "saving the bug report failed");
                        this.set_status("Couldn't save the report", true, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

fn save_folder() -> PathBuf {
    let home = std::env::home_dir().unwrap_or_default();
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

impl Render for ReportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let screenshot_row = match &self.screenshot {
            Some(shot) => h_flex()
                .gap_2()
                .child(div().text_sm().child(format!(
                    "{} attached ({})",
                    shot.name,
                    size_label(shot.bytes.len())
                )))
                .child(
                    Button::new("report-remove-screenshot")
                        .small()
                        .ghost()
                        .label("Remove")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.screenshot = None;
                            cx.notify();
                        })),
                ),
            None => h_flex().gap_2().child(
                Button::new("report-add-screenshot")
                    .small()
                    .outline()
                    .label("Add screenshot…")
                    .on_click(cx.listener(|this, _, _, cx| this.pick_screenshot(cx))),
            ),
        };
        v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .child("Nothing is sent from here. Read the log below and delete anything you don't want to share, then save the report and attach it to a new GitHub issue."),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child(REPORT_FILE))
                    .child(div().text_xs().child(self.report().trim_end().to_string())),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child(
                        "snak.log: the last log lines, with the home folder, ids, tokens, emails and known names replaced",
                    ))
                    .child(Textarea::new(&self.log).disabled(self.loading)),
            )
            .child(screenshot_row)
            .when(self.screenshot.is_some(), |el| {
                el.child(div().text_xs().text_color(muted).child(
                    "Screenshots are attached as they are: crop out names and messages first.",
                ))
            })
            .when_some(self.status.clone(), |el, (text, error)| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(if error { theme.danger } else { muted })
                        .child(text),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("report-copy")
                            .outline()
                            .label("Copy text")
                            .disabled(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                    )
                    .child(
                        Button::new("report-open-issue")
                            .outline()
                            .label("Open GitHub issue")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.open_url(&issue_url(&this.env));
                            })),
                    )
                    .child(
                        Button::new("report-save")
                            .primary()
                            .label("Save report…")
                            .disabled(self.loading || self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

fn size_label(bytes: usize) -> String {
    const KB: usize = 1024;
    if bytes >= KB * KB {
        format!("{:.1} MB", bytes as f64 / (KB * KB) as f64)
    } else {
        format!("{} KB", bytes.div_ceil(KB))
    }
}
