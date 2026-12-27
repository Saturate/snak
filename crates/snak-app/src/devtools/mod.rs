//! A debug-only control endpoint (`--features devtools`) so agents can see
//! and drive a running Snak: see docs/decisions/0002-devtools-endpoint.md.
//! It listens on 127.0.0.1 with a per-run bearer token and writes a
//! discovery file for `snak-devtools`, the MCP server that calls it.

pub mod actions;
pub mod discovery;
pub mod http;

use std::cell::Cell;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, AppContext as _, AsyncApp, WeakEntity};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::app::Snak;
use http::{AppCommand, AppError, AppRequest, Endpoint};

/// Set to `1` to run the endpoint against a real account, not just `--demo`.
pub const ALLOW_ACCOUNT_ENV: &str = "SNAK_DEVTOOLS_ALLOW_ACCOUNT";
const SETTLE_AFTER_ACTIVATE: Duration = Duration::from_millis(600);

#[cfg(all(feature = "devtools", not(debug_assertions)))]
compile_error!("the devtools endpoint is for debug builds only; build without --features devtools");

/// Whether this run may open the endpoint.
pub fn allowed(demo: bool, allow_account: Option<&str>) -> bool {
    demo || allow_account == Some("1")
}

/// Opens the endpoint for `window` if this run allows it; logs and carries on
/// without it otherwise.
pub fn start(demo: bool, window: AnyWindowHandle, snak: WeakEntity<Snak>, cx: &mut App) {
    if !allowed(demo, std::env::var(ALLOW_ACCOUNT_ENV).ok().as_deref()) {
        tracing::warn!(
            "devtools endpoint refused: it runs with --demo only, unless {ALLOW_ACCOUNT_ENV}=1"
        );
        return;
    }
    if let Err(e) = launch(demo, window, snak, cx) {
        tracing::warn!(error = %e, "devtools endpoint not started");
    }
}

fn launch(
    demo: bool,
    window: AnyWindowHandle,
    snak: WeakEntity<Snak>,
    cx: &mut App,
) -> std::io::Result<()> {
    let dir = discovery::dir().ok_or_else(|| std::io::Error::other("no home folder"))?;
    let token = discovery::new_token()?;
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let pid = std::process::id();

    let (app, requests) = mpsc::channel(8);
    let endpoint = Arc::new(Endpoint {
        token: token.clone(),
        pid,
        demo,
        app,
        log: crate::log::path(),
    });
    std::thread::Builder::new()
        .name("snak-devtools".into())
        .spawn(move || serve(listener, endpoint))?;

    let path = discovery::write(
        &dir,
        &discovery::Discovery {
            pid,
            port,
            token: &token,
            demo,
            version: env!("CARGO_PKG_VERSION"),
        },
    )?;
    let shots = dir.clone();
    cx.spawn(async move |cx| answer(requests, window, snak, demo, shots, cx).await)
        .detach();
    let shot = discovery::screenshot_for(&dir, pid);
    cx.on_app_quit(move |_| {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&shot);
        async {}
    })
    .detach();
    tracing::info!(port, demo, "devtools endpoint listening on 127.0.0.1");
    Ok(())
}

fn serve(listener: std::net::TcpListener, endpoint: Arc<Endpoint>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::warn!(error = %e, "devtools endpoint has no runtime");
            return;
        }
    };
    runtime.block_on(async move {
        match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => http::serve(listener, endpoint).await,
            Err(e) => tracing::warn!(error = %e, "devtools endpoint cannot listen"),
        }
    });
}

async fn answer(
    mut requests: mpsc::Receiver<AppRequest>,
    window: AnyWindowHandle,
    snak: WeakEntity<Snak>,
    reveal: bool,
    shots: PathBuf,
    cx: &mut AsyncApp,
) {
    let window_id: Rc<Cell<Option<u32>>> = Rc::default();
    let shooting: Rc<Cell<bool>> = Rc::default();
    while let Some(AppRequest { command, reply }) = requests.recv().await {
        if !reveal && matches!(command, AppCommand::Dispatch(_) | AppCommand::Screenshot) {
            let _ = reply.send(Err(AppError::new(
                403,
                "read-only outside the demo workspace",
            )));
            continue;
        }
        let result = match command {
            AppCommand::AppState => on_window(cx, window, &snak, |snak, window, cx| {
                Ok(snak.devtools_state(reveal, window, cx))
            }),
            AppCommand::ViewTree => on_window(cx, window, &snak, |snak, window, cx| {
                Ok(snak.devtools_view_tree(reveal, window, cx))
            }),
            AppCommand::Dispatch(action) => {
                if action.gpui_action().is_some() {
                    let _ = bring_to_front(cx, window).await;
                }
                on_window(cx, window, &snak, |snak, window, cx| {
                    snak.devtools_run(action, window, cx)
                })
            }
            AppCommand::Screenshot => {
                let Some(slot) = ShotSlot::take(&shooting) else {
                    let _ = reply.send(Err(AppError::new(409, "a screenshot is already running")));
                    continue;
                };
                let shots = shots.clone();
                let window_id = window_id.clone();
                cx.spawn(async move |cx| {
                    let shot = screenshot(cx, window, &shots, &window_id).await;
                    drop(slot);
                    let _ = reply.send(shot.map_err(AppError::from));
                })
                .detach();
                continue;
            }
        };
        let _ = reply.send(result.map_err(AppError::from));
    }
}

/// Held while a screenshot runs, since each one overwrites the same file;
/// dropping it frees the slot.
struct ShotSlot(Rc<Cell<bool>>);

impl ShotSlot {
    fn take(busy: &Rc<Cell<bool>>) -> Option<Self> {
        (!busy.replace(true)).then(|| Self(busy.clone()))
    }
}

impl Drop for ShotSlot {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn on_window(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    snak: &WeakEntity<Snak>,
    f: impl FnOnce(
        &mut Snak,
        &mut gpui_kit::Window,
        &mut gpui_kit::Context<Snak>,
    ) -> Result<Value, String>,
) -> Result<Value, String> {
    cx.update_window(window, |_, window, cx| {
        snak.update(cx, |snak, cx| f(snak, window, cx))
    })
    .map_err(|_| "the window is closed".to_string())?
    .map_err(|_| "the window is closed".to_string())?
}

/// Activates the window and waits for a frame when it isn't active yet:
/// GPUI only draws a focused window, and dispatches actions through the
/// last drawn frame.
async fn bring_to_front(cx: &mut AsyncApp, window: AnyWindowHandle) -> Result<(), String> {
    let active = cx
        .update_window(window, |_, window, _| window.is_window_active())
        .map_err(|_| "the window is closed".to_string())?;
    if active {
        return Ok(());
    }
    cx.update(|cx| cx.activate(true));
    cx.update_window(window, |_, window, _| window.activate_window())
        .map_err(|_| "the window is closed".to_string())?;
    cx.background_executor().timer(SETTLE_AFTER_ACTIVATE).await;
    Ok(())
}

/// Brings the window to the front, then captures it with `screencapture` the way
/// `scripts/screenshot.sh` does.
async fn screenshot(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    shots: &Path,
    window_id: &Cell<Option<u32>>,
) -> Result<Value, String> {
    bring_to_front(cx, window).await?;
    let shots = shots.to_path_buf();
    let known = window_id.get();
    let (id, path) = cx
        .background_executor()
        .spawn(async move { capture(&shots, known) })
        .await?;
    window_id.set(Some(id));
    Ok(json!({ "path": path.display().to_string(), "window_id": id }))
}

#[cfg(target_os = "macos")]
fn capture(shots: &Path, known: Option<u32>) -> Result<(u32, PathBuf), String> {
    use std::process::Command;

    let pid = std::process::id();
    let id = match known {
        Some(id) => id,
        None => {
            let script = shots.join("window.swift");
            std::fs::write(&script, include_str!("../../../../scripts/window.swift"))
                .map_err(|e| format!("cannot write the window finder: {e}"))?;
            let found = Command::new("swift")
                .arg(&script)
                .arg("find")
                .arg(pid.to_string())
                .output()
                .map_err(|e| format!("cannot run swift: {e}"))?;
            String::from_utf8_lossy(&found.stdout)
                .split_whitespace()
                .next()
                .and_then(|id| id.parse().ok())
                .ok_or("no on-screen window for this process")?
        }
    };
    let path = discovery::screenshot_for(shots, pid);
    let status = Command::new("screencapture")
        .arg("-x")
        .arg("-o")
        .arg(format!("-l{id}"))
        .arg(&path)
        .status()
        .map_err(|e| format!("cannot run screencapture: {e}"))?;
    if !status.success() || !path.exists() {
        return Err(
            "screencapture failed; the terminal may need Screen Recording permission".into(),
        );
    }
    Ok((id, path))
}

#[cfg(not(target_os = "macos"))]
fn capture(_: &Path, _: Option<u32>) -> Result<(u32, PathBuf), String> {
    Err("screenshots work on macOS only".into())
}

#[cfg(test)]
mod tests {
    use super::{ShotSlot, allowed};
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn a_second_screenshot_waits_for_the_first_to_finish() {
        let busy: Rc<Cell<bool>> = Rc::default();
        let first = ShotSlot::take(&busy).expect("free at first");
        assert!(ShotSlot::take(&busy).is_none());
        drop(first);
        assert!(ShotSlot::take(&busy).is_some());
    }

    #[test]
    fn a_real_account_needs_the_explicit_opt_in() {
        assert!(allowed(true, None));
        assert!(allowed(false, Some("1")));
        assert!(!allowed(false, None));
        assert!(!allowed(false, Some("true")));
        assert!(!allowed(false, Some("")));
    }
}
