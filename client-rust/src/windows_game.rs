use std::collections::BTreeSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use image::{DynamicImage, RgbaImage};
use windows::Win32::Foundation::{CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;
use windows_capture::window::Window;

use crate::action::Slice;
use crate::agent::{HISTORY_INTERVAL, MemoryFrame, RecentFrames};
use crate::api::{Stop, encode_frame};
use crate::config::Plan;
use crate::run::{FrameData, Game, sleep_or_stop};

// WGC and Win32 must agree on physical rather than DPI-virtualized coordinates.
pub fn enable_dpi_awareness() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub fn stop_key_pressed() -> bool {
    unsafe {
        GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 && GetAsyncKeyState(i32::from(VK_F12.0)) < 0
    }
}

pub fn available_windows() -> Vec<(String, String, isize)> {
    let mut windows = Window::enumerate()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|window| {
            let process = process_name(&window).ok()?;
            let title = window.title().ok()?;
            (!title.is_empty()).then_some((process, title, window.as_raw_hwnd() as isize))
        })
        .collect::<Vec<_>>();
    windows.sort_unstable();
    windows.dedup();
    windows
}

fn process_name(window: &Window) -> Result<String> {
    let pid = window.process_id()?;
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?;
    let mut name = vec![0; 32_768];
    let mut length = name.len() as u32;
    // A process handle stays live only for this query; no process memory access is needed.
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(name.as_mut_ptr()),
            &mut length,
        )
    };
    let close = unsafe { CloseHandle(process) };
    result?;
    close?;
    let path = String::from_utf16_lossy(&name[..length as usize]);
    Ok(path.rsplit('\\').next().unwrap_or(&path).to_owned())
}

#[derive(Default)]
struct Captured {
    frame: Option<FrameData>,
    history: RecentFrames,
    closed: bool,
}

struct Handler {
    shared: Arc<Mutex<Captured>>,
    scratch: Vec<u8>,
    last_frame: Option<Instant>,
    sequence: u64,
    crop_window: bool,
    history_size: Option<(u32, u32)>,
    next_sample: Option<Instant>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (Arc<Mutex<Captured>>, bool, Option<(u32, u32)>);
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> std::result::Result<Self, String> {
        Ok(Self {
            shared: ctx.flags.0,
            crop_window: ctx.flags.1,
            history_size: ctx.flags.2,
            next_sample: None,
            scratch: Vec::new(),
            last_frame: None,
            sequence: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _: InternalCaptureControl,
    ) -> std::result::Result<(), String> {
        let time = Instant::now();
        if self
            .last_frame
            .is_some_and(|previous| time.duration_since(previous) < Duration::from_millis(30))
        {
            return Ok(());
        }
        self.last_frame = Some(time);
        let buffer = if self.crop_window {
            frame.buffer_without_title_bar()
        } else {
            frame.buffer()
        }
        .map_err(|error| error.to_string())?;
        let (width, height) = (buffer.width(), buffer.height());
        if width == 0 || height == 0 {
            return Ok(());
        }
        let pixels = buffer.as_nopadding_buffer(&mut self.scratch).to_vec();
        let rgba = RgbaImage::from_raw(width, height, pixels).ok_or("Invalid WGC frame layout")?;
        self.sequence += 1;
        let result = FrameData::new(self.sequence, time, DynamicImage::ImageRgba8(rgba));
        self.shared.lock().map_err(|_| "Capture lock failed")?.frame = Some(result.clone());
        if let Some(size) = self.history_size
            && self.next_sample.is_none_or(|next| time >= next)
        {
            let next = self.next_sample.unwrap_or(time) + HISTORY_INTERVAL;
            self.next_sample = Some(if next <= time {
                time + HISTORY_INTERVAL
            } else {
                next
            });
            // The capture worker samples even while the controller awaits an API reply.
            // Keep JPEGs in memory, and never hold the capture lock while encoding.
            if let Ok(jpeg) = encode_frame(&result.image, size) {
                self.shared
                    .lock()
                    .map_err(|_| "Capture lock failed")?
                    .history
                    .push(MemoryFrame::new(time, jpeg));
            }
        }
        Ok(())
    }

    fn on_closed(&mut self) -> std::result::Result<(), String> {
        self.shared
            .lock()
            .map_err(|_| "Capture lock failed")?
            .closed = true;
        Ok(())
    }
}

fn start_capture<T: TryInto<GraphicsCaptureItemType> + Send + 'static>(
    item: T,
    frames: Arc<Mutex<Captured>>,
    crop_window: bool,
    history_size: Option<(u32, u32)>,
) -> Result<CaptureControl<Handler, String>> {
    let settings = Settings::new(
        item,
        CursorCaptureSettings::WithCursor,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        (frames, crop_window, history_size),
    );
    Handler::start_free_threaded(settings)
        .map_err(|error| anyhow!("Cannot start Windows Graphics Capture: {error}"))
}

pub struct WindowsGame {
    window: Window,
    capture: Option<CaptureControl<Handler, String>>,
    frames: Arc<Mutex<Captured>>,
    pressed: BTreeSet<String>,
    mouse: Option<MouseHook>,
    mouse_pause: Duration,
    high_resolution_timer: bool,
}

impl WindowsGame {
    pub async fn open(plan: &Plan, stop: &Stop) -> Result<Self> {
        enable_dpi_awareness();
        let window = if let Some(handle) = plan.window_handle {
            let window = Window::from_raw_hwnd(handle as *mut _);
            ensure!(
                window.is_valid()
                    && plan.process_name.as_deref().is_none_or(|process| {
                        process_name(&window).is_ok_and(|name| name.eq_ignore_ascii_case(process))
                    }),
                "The selected game window closed. Select it again."
            );
            window
        } else if let Some(process) = plan.process_name.as_deref() {
            let windows = Window::enumerate().context("Cannot enumerate Windows game windows")?;
            windows
                .into_iter()
                .filter(|window| {
                    process_name(window).is_ok_and(|name| name.eq_ignore_ascii_case(process))
                })
                .max_by_key(|window| {
                    window.rect().ok().map_or(0, |rect| {
                        i64::from((rect.right - rect.left).max(0))
                            * i64::from((rect.bottom - rect.top).max(0))
                    })
                })
                .with_context(|| format!("Open {process} before starting the client"))?
        } else {
            Window::foreground().context("Select the game window during the countdown")?
        };
        let hwnd = HWND(window.as_raw_hwnd());
        // Windows can refuse programmatic foreground changes. The user can focus the same window during the wait.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while unsafe { GetForegroundWindow() } != hwnd {
            stop.check()?;
            ensure!(
                Instant::now() < deadline,
                "Focus the selected game window and retry"
            );
            sleep_or_stop(Duration::from_millis(35), stop).await?;
        }
        let frames = Arc::new(Mutex::new(Captured::default()));
        let capture = if plan.no_crop {
            let monitor = Monitor::from_index(plan.monitor).context("Invalid display index")?;
            start_capture(monitor, Arc::clone(&frames), false, None)?
        } else {
            start_capture(
                window,
                Arc::clone(&frames),
                true,
                plan.vision_agent.then_some(plan.frame_size),
            )?
        };
        let mut game = Self {
            window,
            capture: Some(capture),
            frames,
            pressed: BTreeSet::new(),
            mouse: None,
            mouse_pause: plan.mouse_pause,
            high_resolution_timer: unsafe { timeBeginPeriod(1) } == 0,
        };
        if !plan.mouse_pause.is_zero() {
            game.mouse = Some(MouseHook::start()?);
        }
        Ok(game)
    }
}

impl Game for WindowsGame {
    fn latest(&self) -> Result<Option<FrameData>> {
        let frames = self
            .frames
            .lock()
            .map_err(|_| anyhow!("Capture lock failed"))?;
        ensure!(
            !frames.closed
                && self
                    .capture
                    .as_ref()
                    .is_some_and(|capture| !capture.is_finished()),
            "Game capture ended"
        );
        Ok(frames.frame.clone())
    }

    fn focused(&self) -> bool {
        let hwnd = HWND(self.window.as_raw_hwnd());
        unsafe {
            IsWindow(Some(hwnd)).as_bool()
                && GetForegroundWindow() == hwnd
                && !IsIconic(hwnd).as_bool()
        }
    }

    fn history_before(&self, captured: Instant) -> Result<Vec<MemoryFrame>> {
        Ok(self
            .frames
            .lock()
            .map_err(|_| anyhow!("Capture lock failed"))?
            .history
            .before(captured))
    }

    fn mouse_epoch(&self) -> u64 {
        if self.mouse.is_some() {
            LAST_MOUSE.load(Ordering::Acquire)
        } else {
            0
        }
    }

    fn mouse_paused(&self) -> bool {
        let last = self.mouse_epoch();
        last != 0 && Duration::from_millis(clock_ms().saturating_sub(last)) < self.mouse_pause
    }

    fn active_keys(&self) -> &BTreeSet<String> {
        &self.pressed
    }

    fn release_except(&mut self, keep: &BTreeSet<String>) -> Result<()> {
        let release = self.pressed.difference(keep).cloned().collect::<Vec<_>>();
        let mut failure = None;
        for key in release {
            let mut released = false;
            for _ in 0..3 {
                if send_key(&key, false).is_ok() {
                    released = true;
                    break;
                }
            }
            if released {
                self.pressed.remove(&key);
            } else {
                failure = Some(key);
            }
        }
        if let Some(key) = failure {
            bail!("Could not release {key}");
        }
        Ok(())
    }

    fn slice(&mut self, slice: &Slice, stop: &Stop) -> Result<()> {
        let mut desired = slice.1.clone();
        if desired.contains("ctrl") || desired.contains("ctrlright") {
            desired.remove("f12");
        }
        self.release_except(&desired)?;
        for key in desired {
            stop.check()?;
            ensure!(self.focused(), "Game focus changed before sending input");
            if !self.pressed.contains(&key) {
                send_key(&key, true)?;
                self.pressed.insert(key);
            }
        }
        let [dx, dy, wheel] = slice.0;
        stop.check()?;
        ensure!(
            self.focused(),
            "Game focus changed before sending mouse input"
        );
        if dx != 0 || dy != 0 {
            send_mouse(dx, dy, 0, MOUSEEVENTF_MOVE)?;
        }
        if wheel != 0 {
            send_mouse(0, 0, (wheel * 120) as u32, MOUSEEVENTF_WHEEL)?;
        }
        Ok(())
    }
}

impl Drop for WindowsGame {
    fn drop(&mut self) {
        let _ = self.release_except(&BTreeSet::new());
        if let Some(capture) = self.capture.take() {
            let _ = capture.stop();
        }
        if self.high_resolution_timer {
            unsafe { timeEndPeriod(1) };
        }
    }
}

fn send_mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> Result<()> {
    send_input(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    })
}

fn send_input(input: INPUT) -> Result<()> {
    // Single-item submission makes our held-input bookkeeping reflect what Windows accepted.
    ensure!(
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1,
        "Windows rejected SendInput. Check that the game and client use the same privilege level."
    );
    Ok(())
}

fn send_key(key: &str, pressed: bool) -> Result<()> {
    let mouse = match (key, pressed) {
        ("LMB", true) => Some(MOUSEEVENTF_LEFTDOWN),
        ("LMB", false) => Some(MOUSEEVENTF_LEFTUP),
        ("RMB", true) => Some(MOUSEEVENTF_RIGHTDOWN),
        ("RMB", false) => Some(MOUSEEVENTF_RIGHTUP),
        ("MMB", true) => Some(MOUSEEVENTF_MIDDLEDOWN),
        ("MMB", false) => Some(MOUSEEVENTF_MIDDLEUP),
        _ => None,
    };
    if let Some(flags) = mouse {
        return send_mouse(0, 0, 0, flags);
    }
    let vk = virtual_key(key).with_context(|| format!("Unsupported Windows key {key}"))?;
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
    ensure!(scan != 0, "Cannot map Windows key {key}");
    let mut flags = KEYEVENTF_SCANCODE;
    if scan >> 8 == 0xe0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    send_input(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: (scan & 0xff) as u16,
                dwFlags: flags,
                ..Default::default()
            },
        },
    })
}

fn virtual_key(key: &str) -> Option<u16> {
    let vk = match key {
        "ctrl" => VK_LCONTROL,
        "ctrlright" => VK_RCONTROL,
        "alt" => VK_LMENU,
        "altright" => VK_RMENU,
        "shift" => VK_LSHIFT,
        "shiftright" => VK_RSHIFT,
        "capslock" => VK_CAPITAL,
        "esc" => VK_ESCAPE,
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "backspace" => VK_BACK,
        "enter" => VK_RETURN,
        "printscreen" => VK_SNAPSHOT,
        "insert" => VK_INSERT,
        "delete" => VK_DELETE,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "end" => VK_END,
        "home" => VK_HOME,
        "left" => VK_LEFT,
        "up" => VK_UP,
        "right" => VK_RIGHT,
        "down" => VK_DOWN,
        ";" => VK_OEM_1,
        "=" => VK_OEM_PLUS,
        "," => VK_OEM_COMMA,
        "-" => VK_OEM_MINUS,
        "." => VK_OEM_PERIOD,
        "/" => VK_OEM_2,
        "`" => VK_OEM_3,
        "[" => VK_OEM_4,
        "\\" => VK_OEM_5,
        "]" => VK_OEM_6,
        "'" => VK_OEM_7,
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            return Some(u16::from(key.as_bytes()[0].to_ascii_uppercase()));
        }
        _ => {
            let function = key.strip_prefix('f')?.parse::<u16>().ok()?;
            return (1..=12)
                .contains(&function)
                .then_some(VK_F1.0 + function - 1);
        }
    };
    Some(vk.0)
}

static CLOCK_START: OnceLock<Instant> = OnceLock::new();
static LAST_MOUSE: AtomicU64 = AtomicU64::new(0);

fn clock_ms() -> u64 {
    1 + CLOCK_START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct MouseHook {
    id: u32,
    thread: Option<JoinHandle<()>>,
}

impl MouseHook {
    fn start() -> Result<Self> {
        LAST_MOUSE.store(0, Ordering::Release);
        let (ready, receiver) = mpsc::sync_channel(1);
        let thread = thread::spawn(move || unsafe {
            let mut message = MSG::default();
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
            let hook = GetModuleHandleW(None).and_then(|module| {
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_event), Some(HINSTANCE(module.0)), 0)
            });
            let Ok(hook) = hook else {
                let _ = ready.send(None);
                return;
            };
            if ready.send(Some(GetCurrentThreadId())).is_ok() {
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
            }
            let _ = UnhookWindowsHookEx(hook);
        });
        let id = receiver
            .recv_timeout(Duration::from_secs(2))?
            .context("Could not monitor physical mouse input")?;
        Ok(Self {
            id,
            thread: Some(thread),
        })
    }
}

impl Drop for MouseHook {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

unsafe extern "system" fn mouse_event(code: i32, message: WPARAM, details: LPARAM) -> LRESULT {
    if code >= 0
        && details.0 != 0
        && matches!(
            message.0 as u32,
            WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN
        )
    {
        // WH_MOUSE_LL supplies a valid MSLLHOOKSTRUCT only for this callback invocation.
        let event = unsafe { &*(details.0 as *const MSLLHOOKSTRUCT) };
        if event.flags & LLMHF_INJECTED == 0 {
            LAST_MOUSE.store(clock_ms(), Ordering::Release);
        }
    }
    unsafe { CallNextHookEx(None, code, message, details) }
}
