//! Application wiring: global hotkey registration and async message pumps.
//!
//! Both pumps live for the lifetime of the process. Each received event is
//! marshalled onto GPUI's UI thread through `cx.update`; the shared context is
//! cloned per event so a slow UI update cannot block the next message.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use async_channel::{Receiver, Sender};
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use gpui::App;

use crate::config::ConfigStore;
use crate::dispatch::PsOutcome;
use crate::effects::Effects;
use crate::ui::{self, ActiveWindow};

/// Handles shared by both pumps and the composition root.
pub(crate) struct LauncherContext {
    pub(crate) active_window: ActiveWindow,
    pub(crate) config_store: Rc<RefCell<ConfigStore>>,
    pub(crate) ps_outcome_tx: Sender<PsOutcome>,
    pub(crate) effects: Effects,
}

static FIRST_EVENT_LOGGED: AtomicBool = AtomicBool::new(false);
static FIRST_UI_LOGGED: AtomicBool = AtomicBool::new(false);

pub(crate) fn log_timing(start: Instant, label: &str) {
    use std::io::Write;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let line = format!("[+{elapsed_ms:8.2} ms] {label}\n");
    eprint!("{line}");
    let log_path = std::env::temp_dir().join("shyena-timing.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Registers the launcher toggle hotkey and forwards presses to the UI channel.
/// Release builds register Alt+Backquote; debug builds register Alt+Shift+Backquote
/// so development builds do not clash with installed releases.
fn register_and_forward(tx: Sender<()>, start: Instant) -> GlobalHotKeyManager {
    let manager = GlobalHotKeyManager::new().expect("Failed to initialize GlobalHotKeyManager");

    #[cfg(debug_assertions)]
    let (modifiers, label) = (Modifiers::ALT | Modifiers::SHIFT, "Alt+Shift+Backquote");
    #[cfg(not(debug_assertions))]
    let (modifiers, label) = (Modifiers::ALT, "Alt+Backquote");

    let hotkey = HotKey::new(Some(modifiers), Code::Backquote);
    let hotkey_id = hotkey.id();

    let mut registered = false;
    for attempt in 0..10 {
        if manager.register(hotkey).is_ok() {
            registered = true;
            break;
        }
        if attempt < 9 {
            thread::sleep(Duration::from_millis(50));
        }
    }

    if !registered {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
            use windows::core::HSTRING;

            let msg = HSTRING::from(format!(
                "Failed to register global hotkey ({label}); another application may be using it."
            ));
            let title = HSTRING::from("Shyena - Hotkey Registration Failed");

            // SAFETY: `msg` and `title` are valid null-terminated HSTRING references;
            // passing `None` for HWND binds the modal dialog to the desktop
            unsafe {
                let _ = MessageBoxW(None, &msg, &title, MB_OK | MB_ICONERROR);
            }
        }
        panic!("Failed to register {label} global hotkey");
    }

    log_timing(start, &format!("Global hotkey registered ({label})"));

    let event_receiver = GlobalHotKeyEvent::receiver().clone();
    thread::spawn(move || {
        while let Ok(event) = event_receiver.recv() {
            if event.id == hotkey_id && event.state == HotKeyState::Pressed {
                if !FIRST_EVENT_LOGGED.swap(true, Ordering::Relaxed) {
                    log_timing(start, "First hotkey event received");
                }
                let _ = tx.send_blocking(());
            }
        }
    });

    manager
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn setup_global_hotkey(tx: Sender<()>, start: Instant) -> GlobalHotKeyManager {
    register_and_forward(tx, start)
}

#[cfg(target_os = "windows")]
pub(crate) struct WindowsHotkeyGuard {
    thread_id: u32,
    join_handle: Option<thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl Drop for WindowsHotkeyGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        // SAFETY: `self.thread_id` is a valid Win32 thread ID for the hotkey thread.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawns a dedicated Windows thread that owns `GlobalHotKeyManager`, registers the
/// global hotkey, and runs a Win32 message loop so `WM_HOTKEY` is processed
/// independently of GPUI startup.
#[cfg(target_os = "windows")]
pub(crate) fn spawn_windows_hotkey_thread(tx: Sender<()>, start: Instant) -> WindowsHotkeyGuard {
    let (tid_tx, tid_rx) = std::sync::mpsc::channel();

    let join_handle = thread::Builder::new()
        .name("shyena-hotkey".to_string())
        .spawn(move || {
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, TranslateMessage,
            };

            // SAFETY: `GetCurrentThreadId` has no preconditions.
            let thread_id = unsafe { GetCurrentThreadId() };
            let _ = tid_tx.send(thread_id);

            let _manager = register_and_forward(tx, start);

            let mut msg = MSG::default();
            // Ensure the thread message queue is created before logging readiness.
            // SAFETY: `msg` is a valid out-pointer.
            unsafe {
                let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE);
            }
            log_timing(start, "Win32 message loop ready");

            // SAFETY: `msg` is a valid out-pointer; `None` hwnd retrieves all messages
            // for the current thread. Loop exits on `WM_QUIT` (0) or error (-1).
            while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
                // SAFETY: `msg` was populated by `GetMessageW`.
                unsafe {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
        })
        .expect("Failed to spawn Windows hotkey thread");

    log_timing(start, "Hotkey thread spawned");
    let thread_id = tid_rx.recv().expect("Hotkey thread failed to report TID");

    WindowsHotkeyGuard {
        thread_id,
        join_handle: Some(join_handle),
    }
}

/// Surfaces asynchronous PowerShell outcomes (output or error) in the launcher itself.
/// If the bar was already dismissed, open a fresh window.
pub(crate) fn spawn_outcome_pump(cx: &mut App, rx: Receiver<PsOutcome>, ctx: &LauncherContext) {
    let active = ctx.active_window.clone();
    let ps_outcome_tx = ctx.ps_outcome_tx.clone();
    let store = ctx.config_store.clone();
    let effects = ctx.effects.clone();

    cx.spawn(async move |cx| {
        while let Ok(outcome) = rx.recv().await {
            let active = active.clone();
            let ps_outcome_tx = ps_outcome_tx.clone();
            let store = store.clone();
            let effects = effects.clone();
            let _ = cx.update(move |cx| {
                let handle = active.borrow().as_ref().copied();
                let handle = if let Some(handle) = handle {
                    handle
                } else {
                    let handle = ui::open_search_window(
                        cx,
                        &active,
                        ps_outcome_tx.clone(),
                        &store,
                        &effects,
                    );
                    *active.borrow_mut() = Some(handle);
                    handle
                };

                let update_result = handle.update(cx, |bar, window, cx| match &outcome {
                    PsOutcome::Error(message) => {
                        bar.show_error(message.clone(), window, cx);
                    }
                    PsOutcome::Output { name, text } => {
                        bar.show_ps_output(name.clone(), text.clone(), window, cx);
                    }
                });

                if update_result.is_err() {
                    let handle =
                        ui::open_search_window(cx, &active, ps_outcome_tx, &store, &effects);
                    *active.borrow_mut() = Some(handle);
                    let _ = handle.update(cx, |bar, window, cx| match outcome {
                        PsOutcome::Error(message) => {
                            bar.show_error(message, window, cx);
                        }
                        PsOutcome::Output { name, text } => {
                            bar.show_ps_output(name, text, window, cx);
                        }
                    });
                }
            });
        }
    })
    .detach();
}

/// Turns hotkey events into launcher toggles on the UI thread.
///
/// `keep_alive` holds the real `GlobalHotKeyManager` for the process lifetime;
/// tests pass `()` so no OS-level hotkey is ever registered.
pub(crate) fn spawn_hotkey_pump<K: 'static>(
    cx: &mut App,
    rx: Receiver<()>,
    ctx: &LauncherContext,
    keep_alive: K,
    start: Instant,
) {
    let active = ctx.active_window.clone();
    let ps_outcome_tx = ctx.ps_outcome_tx.clone();
    let store = ctx.config_store.clone();
    let effects = ctx.effects.clone();

    cx.spawn(async move |cx| {
        let _keep_alive = keep_alive;
        log_timing(start, "GPUI event pump started");
        while let Ok(()) = rx.recv().await {
            let active = active.clone();
            let ps_outcome_tx = ps_outcome_tx.clone();
            let store = store.clone();
            let effects = effects.clone();
            let _ = cx.update(move |cx| {
                ui::toggle_search_window(cx, &active, &ps_outcome_tx, &store, &effects);
                if !FIRST_UI_LOGGED.swap(true, Ordering::Relaxed) {
                    log_timing(start, "Corresponding UI action executed");
                }
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use gpui::TestAppContext;

    use super::*;
    use crate::test_support::{RecordingEffects, TestConfig, UI_CONFIG};

    struct PumpHarness {
        ctx: LauncherContext,
        hotkey_tx: Sender<()>,
        ps_tx: Sender<PsOutcome>,
        // Kept alive so the temp config directory survives the test.
        _config: TestConfig,
        effects: Arc<RecordingEffects>,
    }

    fn harness(cx: &TestAppContext) -> PumpHarness {
        let config = TestConfig::new("pump", UI_CONFIG);
        let effects = RecordingEffects::new();
        let (hotkey_tx, hotkey_rx) = async_channel::unbounded();
        let (ps_tx, ps_rx) = async_channel::unbounded();
        let ctx = LauncherContext {
            active_window: Rc::new(RefCell::new(None)),
            config_store: config.store.clone(),
            ps_outcome_tx: ps_tx.clone(),
            effects: effects.clone(),
        };
        cx.update(|app| {
            spawn_hotkey_pump(app, hotkey_rx, &ctx, (), Instant::now());
            spawn_outcome_pump(app, ps_rx, &ctx);
        });
        PumpHarness {
            ctx,
            hotkey_tx,
            ps_tx,
            _config: config,
            effects,
        }
    }

    fn advance(cx: &TestAppContext) {
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.executor().run_until_parked();
    }

    #[gpui::test]
    fn hotkey_toggles_launcher_window(cx: &TestAppContext) {
        let h = harness(cx);

        h.hotkey_tx.send_blocking(()).unwrap();
        advance(cx);
        assert!(h.ctx.active_window.borrow().is_some(), "first press opens");

        h.hotkey_tx.send_blocking(()).unwrap();
        advance(cx);
        assert!(
            h.ctx.active_window.borrow().is_none(),
            "second press closes"
        );
        assert_eq!(h.effects.trims(), 1);
    }

    #[gpui::test]
    fn error_pump_opens_a_window_when_none_exists(cx: &TestAppContext) {
        let h = harness(cx);

        h.ps_tx
            .send_blocking(PsOutcome::Error("brightness: failed".into()))
            .unwrap();
        advance(cx);

        let handle = h
            .ctx
            .active_window
            .borrow()
            .as_ref()
            .copied()
            .expect("pump opens a window");
        let message = cx.update(|app| ui::error_message(&handle, app));
        assert_eq!(message.as_deref(), Some("brightness: failed"));
    }

    #[gpui::test]
    fn error_pump_reuses_an_open_window(cx: &TestAppContext) {
        let h = harness(cx);
        h.hotkey_tx.send_blocking(()).unwrap();
        advance(cx);
        let before = h.ctx.active_window.borrow().as_ref().copied().unwrap();

        h.ps_tx
            .send_blocking(PsOutcome::Error("volume: failed".into()))
            .unwrap();
        advance(cx);

        let after = h.ctx.active_window.borrow().as_ref().copied().unwrap();
        assert_eq!(before, after, "the same window handle is reused");
        let message = cx.update(|app| ui::error_message(&after, app));
        assert_eq!(message.as_deref(), Some("volume: failed"));
    }

    #[gpui::test]
    fn outcome_pump_displays_stdout_in_open_window(cx: &TestAppContext) {
        let h = harness(cx);
        h.hotkey_tx.send_blocking(()).unwrap();
        advance(cx);
        let before = h.ctx.active_window.borrow().as_ref().copied().unwrap();

        h.ps_tx
            .send_blocking(PsOutcome::Output {
                name: "uuid".into(),
                text: "123e4567-e89b-12d3-a456-426614174000".into(),
            })
            .unwrap();
        advance(cx);

        let after = h.ctx.active_window.borrow().as_ref().copied().unwrap();
        assert_eq!(before, after, "the same window handle is reused");
        let output = cx.update(|app| ui::output_message(&after, app));
        assert_eq!(
            output,
            Some((
                "uuid".to_string(),
                "123e4567-e89b-12d3-a456-426614174000".to_string()
            ))
        );
    }
}
