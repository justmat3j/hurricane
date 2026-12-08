#![cfg_attr(windows, windows_subsystem = "windows")]

//! Small native launcher for warming Larp's existing on-disk pipeline cache.
//! The driver owns native pipeline residency; this program never reserves VRAM.

#[cfg(windows)]
mod windows {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock, mpsc};
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, UpdateWindow,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::SystemServices::SS_LEFT;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::Controls::{InitCommonControls, PBM_SETPOS, PBM_SETRANGE32};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const ID_LARP: i32 = 101;
    const ID_GAME: i32 = 102;
    const ID_BROWSE_LARP: i32 = 103;
    const ID_BROWSE_GAME: i32 = 104;
    const ID_START: i32 = 105;
    const ID_CANCEL: i32 = 106;
    const ID_STATUS: i32 = 107;
    const ID_PROGRESS: i32 = 108;
    const ID_CACHE: i32 = 109;
    const ID_BAR: i32 = 110;
    const TIMER: usize = 1;

    #[derive(Debug)]
    enum Event {
        Status(String),
        Progress(u32, u32),
        Finished,
        Failed(String),
    }

    static EVENTS: OnceLock<Mutex<mpsc::Receiver<Event>>> = OnceLock::new();
    static SENDER: OnceLock<mpsc::Sender<Event>> = OnceLock::new();
    static STOP: AtomicBool = AtomicBool::new(false);
    static RUNNING: AtomicBool = AtomicBool::new(false);

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn preferences_path() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("larp")
            .join("launcher.ini")
    }

    fn saved_paths() -> [String; 3] {
        let text = std::fs::read_to_string(preferences_path()).unwrap_or_default();
        let mut lines = text.lines().map(str::to_owned);
        [
            lines.next().unwrap_or_default(),
            lines.next().unwrap_or_default(),
            lines.next().unwrap_or_default(),
        ]
    }

    unsafe fn text(hwnd: HWND, value: &str) {
        let value = wide(value);
        unsafe {
            SetWindowTextW(hwnd, value.as_ptr());
        }
    }

    unsafe fn child(
        parent: HWND,
        class: &str,
        label: &str,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
    ) -> HWND {
        let class = wide(class);
        let label = wide(label);
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                label.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                parent,
                id as isize as _,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if !hwnd.is_null() {
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETFONT,
                    GetStockObject(DEFAULT_GUI_FONT) as usize,
                    1,
                );
            }
        }
        hwnd
    }

    unsafe fn get_text(hwnd: HWND) -> String {
        let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n]).trim().to_owned()
    }

    unsafe fn browse(owner: HWND, title: &str) -> Option<String> {
        let mut path = vec![0u16; 32768];
        let title = wide(title);
        let filter = wide("Executable files (*.exe)\0*.exe\0All files (*.*)\0*.*\0\0");
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = path.as_mut_ptr();
        ofn.nMaxFile = path.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
        if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
            return None;
        }
        let end = path.iter().position(|c| *c == 0).unwrap_or(path.len());
        Some(String::from_utf16_lossy(&path[..end]))
    }

    fn emit(event: Event) {
        if let Some(tx) = SENDER.get() {
            let _ = tx.send(event);
        }
    }

    fn parse_progress(line: &str) -> Option<(u32, u32)> {
        // tracing's structured event is formatted as `made=123 of=456`.
        let number_after = |key: &str| -> Option<u32> {
            let start = line.find(key)? + key.len();
            let digits: String = line[start..]
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        };
        Some((number_after("made=")?, number_after("of=")?))
    }

    fn run_phase(launcher: &Path, game: &Path, cache: &Path, warm: bool) -> Result<(), String> {
        let phase = if warm {
            "Warming pipelines recorded by previous runs…"
        } else {
            "Starting the game…"
        };
        emit(Event::Status(phase.into()));
        let mut command = Command::new(launcher);
        command
            .arg("run")
            .arg(game)
            .args(["--execute", "--console", "series-s"])
            .current_dir(game.parent().unwrap_or(Path::new(".")))
            .env("LARP_CACHE_DIR", cache)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if warm {
            command.env("LARP_PRELOAD", "1");
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("Could not start {}: {e}", launcher.display()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Could not capture Larp progress output".to_owned())?;
        let reader = thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut last_error = None;
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if let Some((made, of)) = parse_progress(&line) {
                    emit(Event::Progress(made, of));
                }
                if line.contains(" ERROR ")
                    || line.contains(" WARN ")
                    || line.starts_with("Error:")
                    || line.starts_with("Caused by:")
                {
                    last_error = Some(line);
                }
            }
            last_error
        });
        let result = supervise(&mut child, if warm { "Warm-up" } else { "Game" });
        let last_error = reader.join().ok().flatten();
        if let Err(error) = result {
            return Err(last_error.map_or(error.clone(), |line| format!("{error}\n{line}")));
        }
        if warm {
            emit(Event::Status(
                "Warm-up complete. Launching normal play…".into(),
            ));
        }
        Ok(())
    }

    fn supervise(child: &mut Child, phase: &str) -> Result<(), String> {
        loop {
            if STOP.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{phase} cancelled."));
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("Unable to read Larp process: {e}"))?
            {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "Larp exited with {status}. See the runtime error shown below, if available."
                ));
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn start(larp: String, game: String, cache: String) {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
        STOP.store(false, Ordering::Relaxed);
        if let Some(tx) = SENDER.get() {
            let _ = tx.send(Event::Status("Checking selected files…".into()));
        }
        thread::spawn(move || {
            let result = (|| {
                let larp = PathBuf::from(larp);
                let game = PathBuf::from(game);
                let cache = PathBuf::from(cache);
                if !larp.is_file() || !game.is_file() {
                    return Err("Choose an existing larp.exe and game executable.".into());
                }
                std::fs::create_dir_all(&cache)
                    .map_err(|e| format!("Cannot create cache folder {}: {e}", cache.display()))?;
                run_phase(&larp, &game, &cache, true)?;
                if STOP.load(Ordering::Relaxed) {
                    return Err("Warm-up cancelled.".into());
                }
                run_phase(&larp, &game, &cache, false)?;
                Ok::<(), String>(())
            })();
            RUNNING.store(false, Ordering::SeqCst);
            match result {
                Ok(()) => emit(Event::Finished),
                Err(e) => emit(Event::Failed(e)),
            }
        });
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match msg {
            WM_CREATE => unsafe {
                child(
                    hwnd,
                    "STATIC",
                    "LARP  /  PIPELINE WARMER",
                    SS_LEFT,
                    24,
                    18,
                    430,
                    30,
                    0,
                );
                child(
                    hwnd,
                    "STATIC",
                    "Runtime executable",
                    SS_LEFT,
                    24,
                    65,
                    150,
                    22,
                    0,
                );
                let default_larp = std::env::current_exe()
                    .ok()
                    .filter(|p| p.file_name().is_some_and(|n| n == "larp-launcher.exe"))
                    .and_then(|p| {
                        p.with_file_name("larp.exe")
                            .exists()
                            .then(|| p.with_file_name("larp.exe"))
                    });
                let saved = saved_paths();
                let larp_default_text = default_larp
                    .as_deref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let larp_text = if saved[0].is_empty() {
                    &larp_default_text
                } else {
                    &saved[0]
                };
                child(
                    hwnd,
                    "EDIT",
                    larp_text,
                    WS_BORDER | ES_AUTOHSCROLL as u32,
                    24,
                    88,
                    360,
                    28,
                    ID_LARP,
                );
                child(
                    hwnd,
                    "BUTTON",
                    "Browse…",
                    BS_PUSHBUTTON as u32,
                    396,
                    88,
                    90,
                    28,
                    ID_BROWSE_LARP,
                );
                child(
                    hwnd,
                    "STATIC",
                    "Game executable",
                    SS_LEFT,
                    24,
                    132,
                    150,
                    22,
                    0,
                );
                child(
                    hwnd,
                    "EDIT",
                    &saved[1],
                    WS_BORDER | ES_AUTOHSCROLL as u32,
                    24,
                    155,
                    360,
                    28,
                    ID_GAME,
                );
                child(
                    hwnd,
                    "BUTTON",
                    "Browse…",
                    BS_PUSHBUTTON as u32,
                    396,
                    155,
                    90,
                    28,
                    ID_BROWSE_GAME,
                );
                child(
                    hwnd,
                    "STATIC",
                    "Shared shader / pipeline cache",
                    SS_LEFT,
                    24,
                    200,
                    300,
                    22,
                    0,
                );
                let default_cache = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("larp")
                    .join("cache");
                let cache_default_text = default_cache.to_string_lossy().into_owned();
                let cache_text = if saved[2].is_empty() {
                    &cache_default_text
                } else {
                    &saved[2]
                };
                child(
                    hwnd,
                    "EDIT",
                    cache_text,
                    WS_BORDER | ES_AUTOHSCROLL as u32,
                    24,
                    223,
                    462,
                    28,
                    ID_CACHE,
                );
                child(
                    hwnd,
                    "STATIC",
                    "Warm-up uses earlier pipeline history. A cold first run discovers pipelines during play.",
                    SS_LEFT,
                    24,
                    265,
                    462,
                    38,
                    ID_STATUS,
                );
                child(
                    hwnd,
                    "STATIC",
                    "Ready",
                    SS_LEFT,
                    24,
                    306,
                    462,
                    24,
                    ID_PROGRESS,
                );
                child(hwnd, "msctls_progress32", "", 0, 24, 334, 462, 16, ID_BAR);
                SendMessageW(GetDlgItem(hwnd, ID_BAR), PBM_SETRANGE32, 0, 1000);
                child(
                    hwnd,
                    "BUTTON",
                    "Warm pipelines  →  Play",
                    BS_DEFPUSHBUTTON as u32,
                    24,
                    350,
                    260,
                    38,
                    ID_START,
                );
                child(
                    hwnd,
                    "BUTTON",
                    "Cancel",
                    BS_PUSHBUTTON as u32,
                    300,
                    350,
                    90,
                    38,
                    ID_CANCEL,
                );
                EnableWindow(GetDlgItem(hwnd, ID_CANCEL), 0);
                SetTimer(hwnd, TIMER, 150, None);
                0
            },
            WM_COMMAND => unsafe {
                let id = (w & 0xffff) as i32;
                match id {
                    ID_BROWSE_LARP | ID_BROWSE_GAME => {
                        if let Some(path) = browse(
                            hwnd,
                            if id == ID_BROWSE_LARP {
                                "Select larp.exe"
                            } else {
                                "Select the game executable"
                            },
                        ) {
                            let edit = GetDlgItem(
                                hwnd,
                                if id == ID_BROWSE_LARP {
                                    ID_LARP
                                } else {
                                    ID_GAME
                                },
                            );
                            text(edit, &path);
                        }
                    }
                    ID_START => {
                        let larp = get_text(GetDlgItem(hwnd, ID_LARP));
                        let game = get_text(GetDlgItem(hwnd, ID_GAME));
                        let cache = get_text(GetDlgItem(hwnd, ID_CACHE));
                        if let Some(parent) = preferences_path().parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(
                            preferences_path(),
                            format!("{larp}\n{game}\n{cache}\n"),
                        );
                        EnableWindow(GetDlgItem(hwnd, ID_START), 0);
                        EnableWindow(GetDlgItem(hwnd, ID_CANCEL), 1);
                        start(larp, game, cache);
                    }
                    ID_CANCEL => STOP.store(true, Ordering::Relaxed),
                    _ => {}
                }
                0
            },
            WM_TIMER if w == TIMER => unsafe {
                if let Some(rx) = EVENTS.get() {
                    if let Ok(rx) = rx.lock() {
                        while let Ok(event) = rx.try_recv() {
                            match event {
                                Event::Status(s) => text(GetDlgItem(hwnd, ID_STATUS), &s),
                                Event::Progress(made, of) => {
                                    let label = if of > 0 {
                                        format!("Compiling/loading pipelines: {made} / {of}")
                                    } else {
                                        "Preparing pipeline warm-up…".into()
                                    };
                                    text(GetDlgItem(hwnd, ID_PROGRESS), &label);
                                    if of > 0 {
                                        let value =
                                            (made.min(of) as u64 * 1000 / of as u64) as usize;
                                        SendMessageW(
                                            GetDlgItem(hwnd, ID_BAR),
                                            PBM_SETPOS,
                                            value,
                                            0,
                                        );
                                    }
                                }
                                Event::Finished => {
                                    EnableWindow(GetDlgItem(hwnd, ID_START), 1);
                                    EnableWindow(GetDlgItem(hwnd, ID_CANCEL), 0);
                                    text(GetDlgItem(hwnd, ID_STATUS), "Game process exited.");
                                    text(GetDlgItem(hwnd, ID_PROGRESS), "Ready");
                                }
                                Event::Failed(s) => {
                                    EnableWindow(GetDlgItem(hwnd, ID_START), 1);
                                    EnableWindow(GetDlgItem(hwnd, ID_CANCEL), 0);
                                    text(GetDlgItem(hwnd, ID_STATUS), &s);
                                    text(GetDlgItem(hwnd, ID_PROGRESS), "Warm-up stopped");
                                }
                            }
                        }
                    }
                }
                0
            },
            WM_DESTROY => unsafe {
                STOP.store(true, Ordering::Relaxed);
                KillTimer(hwnd, TIMER);
                PostQuitMessage(0);
                0
            },
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    pub fn main() {
        let (tx, rx) = mpsc::channel();
        let _ = SENDER.set(tx);
        let _ = EVENTS.set(Mutex::new(rx));
        let class = wide("LarpPipelineWarmupWindow");
        let title = wide("Larp Pipeline Warmer");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: class.as_ptr(),
            hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
            hbrBackground: (COLOR_WINDOW + 1) as _,
            ..unsafe { std::mem::zeroed() }
        };
        unsafe {
            InitCommonControls();
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                530,
                445,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            let mut msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    windows::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("larp-launcher is a Windows-only executable");
}
