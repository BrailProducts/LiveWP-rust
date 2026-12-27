//! The color behind the taskbar: finding the taskbars, and painting or clearing them.
//!
//! `SetWindowCompositionAttribute` puts a color behind each taskbar. That is all Windows 10
//! needs. The taskbar of Windows 11 22H2 and later covers it with a XAML background, which only
//! code inside Explorer can change: [`Taskbars`] has Explorer load `frame_taskbar_tap.dll` for
//! that, through `InitializeXamlDiagnosticsEx`. There the library paints the color, and the
//! window only gets a clear one, without which it is black behind the XAML. The library gives
//! the background back when it is told to stop or when this process ends.

use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use windows::Win32::Foundation::{HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, PostMessageW, WM_DWMCOMPOSITIONCHANGED,
};
use windows::core::{BOOL, GUID, HRESULT, HSTRING, PCWSTR, s, w};

/// The first build whose taskbar has a XAML background (Windows 11 22H2).
const FIRST_XAML_BACKGROUND_BUILD: u32 = 22621;
/// The class in `frame_taskbar_tap.dll`.
const CLSID_TASKBAR_TAP: GUID = GUID::from_u128(0x5b0c1f0e_7d0a_4c57_9d5f_6f1b0c0a8e21);
/// `ERROR_NOT_FOUND`: another XAML diagnostics session has this connection name.
const NAME_TAKEN: HRESULT = HRESULT(0x8007_0490_u32.cast_signed());
/// Explorer may not have its taskbar yet when it has just started.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const MAX_TRIES: u32 = 6;
/// Pairs of window and color in the memory shared with the library.
const COLOR_SLOTS: usize = 16;

/// A color behind a taskbar. An `alpha` of 0 shows what is behind it, 255 hides that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarColor {
    pub rgb: [u8; 3],
    pub alpha: u8,
}

const CLEAR: TaskbarColor = TaskbarColor {
    rgb: [0; 3],
    alpha: 0,
};

/// Paints the taskbars until it is dropped. Changes nothing before the first [`Self::paint`].
pub struct Taskbars {
    /// The library as installed.
    library: PathBuf,
    /// Where the copy that Explorer loads goes. Explorer keeps it open until it ends, and the
    /// installed one must stay replaceable for updates.
    copy_dir: PathBuf,
    painted: bool,
    tap: Option<Tap>,
}

impl Taskbars {
    #[must_use]
    pub const fn new(library: PathBuf, copy_dir: PathBuf) -> Self {
        Self {
            library,
            copy_dir,
            painted: false,
            tap: None,
        }
    }

    /// Paints every taskbar with the color for its display (a device name such as
    /// `\\.\DISPLAY1`). Call it regularly: Explorer resets the color now and then, and brings
    /// new taskbars when it restarts or a display is added.
    pub fn paint(&mut self, color_of: impl Fn(&str) -> TaskbarColor) {
        let bars: Vec<(HWND, TaskbarColor)> = taskbars()
            .into_iter()
            .map(|bar| (bar, color_of(&display_of(bar))))
            .collect();
        let Some((first, _)) = bars.first() else {
            return;
        };
        self.painted = true;
        if windows_build() >= FIRST_XAML_BACKGROUND_BUILD {
            self.paint_xaml(explorer_of(*first), &bars);
            for (bar, _) in bars {
                set_color(bar, Some(CLEAR));
            }
        } else {
            for (bar, color) in bars {
                set_color(bar, Some(color));
            }
        }
    }

    /// Gives the taskbars back to Windows.
    pub fn restore(&mut self) {
        if !std::mem::take(&mut self.painted) {
            return;
        }
        self.tap = None;
        for bar in taskbars() {
            set_color(bar, None);
            if windows_build() >= FIRST_XAML_BACKGROUND_BUILD {
                continue;
            }
            // Windows 10 sets its own background again when told that composition changed.
            // SAFETY: A message without pointers to a window of another process.
            let _ =
                unsafe { PostMessageW(Some(bar), WM_DWMCOMPOSITIONCHANGED, WPARAM(1), LPARAM(0)) };
        }
    }

    fn paint_xaml(&mut self, explorer: u32, bars: &[(HWND, TaskbarColor)]) {
        let tries = match &mut self.tap {
            Some(tap) if tap.explorer == explorer => match tap.poll() {
                TapState::Working => {
                    if let Some(link) = &mut tap.link {
                        link.send(bars);
                    }
                    return;
                }
                TapState::Failed(tries, since)
                    if tries >= MAX_TRIES || since.elapsed() < RETRY_AFTER =>
                {
                    return;
                }
                TapState::Failed(tries, _) => tries,
            },
            _ => 0,
        };
        self.tap = None;
        self.tap = Some(Tap::start(
            explorer,
            tries + 1,
            bars,
            &self.library,
            &self.copy_dir,
        ));
    }
}

impl Drop for Taskbars {
    fn drop(&mut self) {
        self.restore();
    }
}

#[derive(Clone, Copy)]
enum TapState {
    /// Being loaded, or loaded.
    Working,
    /// How many tries failed so far, and when the last one did.
    Failed(u32, Instant),
}

/// The library in one Explorer process. Dropping it brings the background back.
struct Tap {
    explorer: u32,
    link: Option<TapLink>,
    loading: Option<JoinHandle<Result<(), String>>>,
    tries: u32,
    state: TapState,
}

impl Tap {
    fn start(
        explorer: u32,
        tries: u32,
        bars: &[(HWND, TaskbarColor)],
        library: &Path,
        copy_dir: &Path,
    ) -> Self {
        let started = TapLink::create()
            .map_err(|err| err.to_string())
            .and_then(|mut link| {
                link.send(bars);
                let data = format!("{}:{}", std::process::id(), link.name);
                let (library, copy_dir) = (library.to_path_buf(), copy_dir.to_path_buf());
                // Explorer answers when it is ready to, so this does not wait for it.
                let loading = thread::Builder::new()
                    .name("frame-taskbar".into())
                    .spawn(move || {
                        let copy = copy_library(&library, &copy_dir)
                            .map_err(|err| format!("cannot copy `{}`: {err}", library.display()))?;
                        load_into(explorer, &copy, &data)
                    })
                    .map_err(|err| err.to_string())?;
                Ok((link, loading))
            });
        let (link, loading, state) = match started {
            Ok((link, loading)) => (Some(link), Some(loading), TapState::Working),
            Err(err) => {
                tracing::warn!("cannot change the taskbar background: {err}");
                (None, None, TapState::Failed(tries, Instant::now()))
            }
        };
        Self {
            explorer,
            link,
            loading,
            tries,
            state,
        }
    }

    fn poll(&mut self) -> TapState {
        if let Some(loading) = self.loading.take_if(|l| l.is_finished()) {
            let result = loading
                .join()
                .unwrap_or_else(|_| Err("the loading thread ended early".into()));
            if let Err(err) = result {
                tracing::warn!(tries = self.tries, "taskbar background stays: {err}");
                self.state = TapState::Failed(self.tries, Instant::now());
            }
        }
        self.state
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // Once loaded, the library has its own hold on what the link shares; until then it must
        // stay. The library sees the event also when it is set before.
        if let Some(link) = &self.link {
            link.stop();
        }
        if let Some(loading) = self.loading.take() {
            let _ = loading.join();
        }
    }
}

/// What the library reads: see the start of `frame_taskbar_tap`.
struct TapLink {
    name: String,
    stop: OwnedHandle,
    changed: OwnedHandle,
    /// Keeps `colors` alive.
    _memory: OwnedHandle,
    colors: MEMORY_MAPPED_VIEW_ADDRESS,
    sent: Vec<(HWND, TaskbarColor)>,
}

impl TapLink {
    fn create() -> windows::core::Result<Self> {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"Local\frame-rust-taskbar-{}-{number}", std::process::id());
        let named = |kind: &str| HSTRING::from(format!("{name}-{kind}"));
        let size = COLOR_SLOTS * size_of::<[u64; 2]>();
        // SAFETY: The names live for the calls, and each handle gets one owner.
        unsafe {
            let own = |handle: HANDLE| OwnedHandle::from_raw_handle(handle.0);
            let stop = own(CreateEventW(None, true, false, &named("stop"))?);
            let changed = own(CreateEventW(None, false, false, &named("changed"))?);
            let memory = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                &named("colors"),
            )?;
            let memory = own(memory);
            let view = HANDLE(memory.as_raw_handle());
            let colors = MapViewOfFile(view, FILE_MAP_WRITE, 0, 0, size);
            if colors.Value.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            Ok(Self {
                name,
                stop,
                changed,
                _memory: memory,
                colors,
                sent: Vec::new(),
            })
        }
    }

    /// Hands the colors over when they changed.
    fn send(&mut self, bars: &[(HWND, TaskbarColor)]) {
        if self.sent == bars {
            return;
        }
        self.sent = bars.to_vec();
        // SAFETY: The view has this size, is aligned to a page, lives as long as `self`, and is
        // only used as atomics.
        let slots = unsafe {
            std::slice::from_raw_parts(self.colors.Value.cast::<[AtomicU64; 2]>(), COLOR_SLOTS)
        };
        for (at, [window, color]) in slots.iter().enumerate() {
            let (bar, argb) = bars.get(at).map_or((0, 0), |(bar, color)| {
                let [r, g, b] = color.rgb;
                let argb = u32::from_be_bytes([color.alpha, r, g, b]);
                (bar.0 as u64, u64::from(argb))
            });
            color.store(argb, Ordering::Release);
            window.store(bar, Ordering::Release);
        }
        set_event(&self.changed);
    }

    fn stop(&self) {
        set_event(&self.stop);
    }
}

impl Drop for TapLink {
    fn drop(&mut self) {
        // SAFETY: Mapped in `create` and not used after this.
        let _ = unsafe { UnmapViewOfFile(self.colors) };
    }
}

fn set_event(event: &OwnedHandle) {
    // SAFETY: An open event of ours.
    let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
}

/// Copies the library under a name made of its content, so that a new version gets a new file
/// while Explorer still holds the old one. Returns the copy.
fn copy_library(library: &Path, dir: &Path) -> io::Result<PathBuf> {
    const PREFIX: &str = "frame_taskbar_tap-";
    let bytes = fs::read(library)?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let copy = dir.join(format!("{PREFIX}{:016x}.dll", hasher.finish()));
    fs::create_dir_all(dir)?;
    if fs::read(&copy).ok().as_ref() != Some(&bytes) {
        fs::write(&copy, &bytes)?;
    }
    for old in fs::read_dir(dir)?.flatten() {
        if old.path() != copy && old.file_name().to_string_lossy().starts_with(PREFIX) {
            // One that is still loaded goes another time.
            let _ = fs::remove_file(old.path());
        }
    }
    Ok(copy)
}

fn load_into(explorer: u32, library: &Path, data: &str) -> Result<(), String> {
    type InitializeXamlDiagnosticsEx =
        unsafe extern "system" fn(PCWSTR, u32, PCWSTR, PCWSTR, GUID, PCWSTR) -> HRESULT;
    // SAFETY: A library of Windows, taken from its own folder. It stays loaded.
    let xaml = unsafe {
        LoadLibraryExW(
            w!("Windows.UI.Xaml.dll"),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|err| format!("cannot load Windows.UI.Xaml.dll: {err}"))?;
    // SAFETY: `xaml` is a loaded module and the name is NUL-terminated.
    let initialize = unsafe { GetProcAddress(xaml, s!("InitializeXamlDiagnosticsEx")) }
        .ok_or("Windows has no XAML diagnostics")?;
    // SAFETY: The signature is the one in `xamlOM.h`.
    let initialize: InitializeXamlDiagnosticsEx = unsafe { std::mem::transmute(initialize) };

    let (library, data) = (HSTRING::from(library), HSTRING::from(data));
    let mut result = NAME_TAKEN;
    for number in 1..=64 {
        let name = HSTRING::from(format!("VisualDiagConnection{number}"));
        // SAFETY: Every string lives for the call.
        result = unsafe {
            initialize(
                PCWSTR(name.as_ptr()),
                explorer,
                PCWSTR::null(),
                PCWSTR(library.as_ptr()),
                CLSID_TASKBAR_TAP,
                PCWSTR(data.as_ptr()),
            )
        };
        if result != NAME_TAKEN {
            break;
        }
    }
    result.ok().map_err(|err| err.to_string())
}

fn explorer_of(bar: HWND) -> u32 {
    let mut explorer = 0;
    // SAFETY: `explorer` lives for the call.
    unsafe { GetWindowThreadProcessId(bar, Some(&mut explorer)) };
    explorer
}

/// The taskbar of the main display, then those of the others.
fn taskbars() -> Vec<HWND> {
    let mut bars = Vec::new();
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut last = None;
        // SAFETY: `class` is a static NUL-terminated string.
        while let Ok(bar) = unsafe { FindWindowExW(None, last, class, None) } {
            if bar.0.is_null() {
                break;
            }
            bars.push(bar);
            last = Some(bar);
        }
    }
    bars
}

/// Device name of the display `window` is on.
fn display_of(window: HWND) -> String {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` is as large as its `cbSize` says and lives for the call.
    let known = unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, (&raw mut info).cast())
    };
    if !known.as_bool() {
        return String::new();
    }
    let len = info.szDevice.iter().position(|c| *c == 0);
    String::from_utf16_lossy(&info.szDevice[..len.unwrap_or(info.szDevice.len())])
}

/// Puts `color` behind the taskbar, or nothing at all for `None`.
fn set_color(bar: HWND, color: Option<TaskbarColor>) {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        /// `0xAABBGGRR`.
        color: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionAttribute {
        attribute: u32,
        data: *mut c_void,
        size: usize,
    }
    type SetWindowCompositionAttribute =
        unsafe extern "system" fn(HWND, *mut CompositionAttribute) -> BOOL;
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_DISABLED: u32 = 0;
    const ACCENT_ENABLE_TRANSPARENTGRADIENT: u32 = 2;

    static SET: OnceLock<Option<SetWindowCompositionAttribute>> = OnceLock::new();
    let set = SET.get_or_init(|| {
        // SAFETY: `user32.dll` is always loaded, and the signature is the known one of this
        // undocumented function.
        unsafe {
            let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
            GetProcAddress(user32, s!("SetWindowCompositionAttribute"))
                .map(|f| std::mem::transmute::<_, SetWindowCompositionAttribute>(f))
        }
    });
    let Some(set) = set else {
        return;
    };
    let mut policy = AccentPolicy {
        state: ACCENT_DISABLED,
        flags: 0,
        color: 0,
        animation: 0,
    };
    if let Some(TaskbarColor {
        rgb: [r, g, b],
        alpha,
    }) = color
    {
        policy.state = ACCENT_ENABLE_TRANSPARENTGRADIENT;
        // The color covers the whole window.
        policy.flags = 2;
        policy.color = u32::from_le_bytes([r, g, b, alpha]);
    }
    let mut attribute = CompositionAttribute {
        attribute: WCA_ACCENT_POLICY,
        data: (&raw mut policy).cast(),
        size: size_of::<AccentPolicy>(),
    };
    // SAFETY: Both structs live for the call and have the layout the function expects.
    let _ = unsafe { set(bar, &mut attribute) };
}

/// Whether the taskbar uses the light theme, with dark icons and text.
#[must_use]
pub fn taskbar_is_light() -> bool {
    let mut value = 0_u32;
    read_registry(
        HKEY_CURRENT_USER,
        w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
        w!("SystemUsesLightTheme"),
        std::slice::from_mut(&mut value),
        false,
    ) && value != 0
}

fn windows_build() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let mut text = [0_u16; 16];
        read_registry(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            w!("CurrentBuildNumber"),
            &mut text,
            true,
        );
        String::from_utf16_lossy(&text)
            .trim_end_matches('\0')
            .parse()
            .unwrap_or(0)
    })
}

/// Reads a string (`text`) or a number into `value`, and returns whether that worked.
fn read_registry<T: Copy>(
    root: HKEY,
    key: PCWSTR,
    name: PCWSTR,
    value: &mut [T],
    text: bool,
) -> bool {
    let kind = if text {
        RRF_RT_REG_SZ
    } else {
        RRF_RT_REG_DWORD
    };
    let mut size = size_of_val(value) as u32;
    // SAFETY: `value` has room for `size` bytes and any bytes are valid for the integers read.
    unsafe {
        RegGetValueW(
            root,
            key,
            name,
            kind,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_copy_follows_the_content_and_replaces_older_ones() {
        let dir = std::env::temp_dir().join(format!("frame-tap-copy-{}", std::process::id()));
        let library = dir.join("installed.dll");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&library, b"one").unwrap();
        let copies = dir.join("copies");
        let first = copy_library(&library, &copies).unwrap();
        assert_eq!(copy_library(&library, &copies).unwrap(), first);

        fs::write(&library, b"two").unwrap();
        let second = copy_library(&library, &copies).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&second).unwrap(), b"two");
        assert!(!first.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn windows_tells_its_build() {
        assert!(windows_build() >= 10240);
    }
}
