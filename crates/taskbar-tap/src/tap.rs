use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_POINTER, HANDLE, HWND,
    S_FALSE, S_OK, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IClassFactory, IClassFactory_Impl,
};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::System::Threading::{
    INFINITE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE,
    WaitForMultipleObjects,
};
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
use windows::core::{
    BOOL, BSTR, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Ref, Result, implement, w,
};

use crate::xaml_diagnostics::{
    Color, IDesktopWindowXamlSourceNative, IPanel, ISolidColorBrushFactory, IUIElement,
    IVisualTreeService, IVisualTreeServiceCallback_Impl, IVisualTreeServiceCallback2,
    IVisualTreeServiceCallback2_Impl, IXamlDiagnostics, InstanceHandle, MUTATION_ADD,
    ParentChildRelation, VisualElement,
};

/// The class `frame_desktop_host::taskbar` asks for.
const CLSID_TASKBAR_TAP: GUID = GUID::from_u128(0x5b0c1f0e_7d0a_4c57_9d5f_6f1b0c0a8e21);
/// Pairs of window and color in the shared memory.
const COLOR_SLOTS: usize = 16;
/// How soon to look again at a taskbar that was still being built.
const LOOK_AGAIN_MS: u32 = 500;
/// How often to do so in a row.
const MAX_LOOKS: u32 = 10;

/// A diagnostics object, used on the thread of the taskbar and on ours.
#[derive(Clone)]
struct Shared<T>(T);
// SAFETY: The objects of a XAML diagnostics session may be called from any thread:
// `AdviseVisualTreeChange` must even not be called on the thread that hands out the site.
unsafe impl<T> Send for Shared<T> {}
// SAFETY: As above.
unsafe impl<T> Sync for Shared<T> {}

/// Changes the taskbar backgrounds it is told about. XAML calls it on the thread the elements
/// belong to, for the whole tree when it is registered and for every later change.
#[implement(IVisualTreeServiceCallback2)]
struct TreeWatcher {
    diagnostics: Shared<IXamlDiagnostics>,
    walk: Arc<Walk>,
}

/// What the thread that walks the tree shares with the callback.
struct Walk {
    owner: Owner,
    /// Bring the backgrounds back instead.
    restore: AtomicBool,
    /// The element each one is in, to get from a background to its window.
    parents: Mutex<HashMap<InstanceHandle, InstanceHandle>>,
    /// A background had no window yet, so the tree must be walked again.
    incomplete: AtomicBool,
}

impl TreeWatcher {
    /// Hides a background rectangle, or shows it again.
    fn set_rectangle(&self, rectangle: InstanceHandle) -> Result<()> {
        let opacity = if self.walk.restore.load(Ordering::Acquire) {
            1.0
        } else {
            0.0
        };
        let rectangle: IUIElement = self.element(rectangle)?;
        // SAFETY: This is the thread of the element.
        unsafe { rectangle.put_Opacity(opacity) }.ok()
    }

    /// Colors the panel around the rectangles, which Windows leaves empty, or empties it again.
    fn set_panel(&self, handle: InstanceHandle) -> Result<()> {
        let panel: IPanel = self.element(handle)?;
        let brush = if self.walk.restore.load(Ordering::Acquire) {
            None
        } else {
            let window = self
                .window_of(handle)
                .inspect_err(|_| self.walk.incomplete.store(true, Ordering::Release))?;
            self.walk
                .owner
                .color_of(window)
                .map(new_brush)
                .transpose()?
        };
        let brush = brush
            .as_ref()
            .map_or(std::ptr::null_mut(), IUnknown::as_raw);
        // SAFETY: This is the thread of the panel, and `brush` is an `IBrush` or null.
        unsafe { panel.put_Background(brush) }.ok()
    }

    fn element<T: Interface>(&self, handle: InstanceHandle) -> Result<T> {
        let mut instance = None;
        // SAFETY: `instance` lives for the call and takes ownership of the reference.
        unsafe {
            self.diagnostics
                .0
                .GetIInspectableFromHandle(handle, &mut instance)
        }
        .ok()?;
        instance.ok_or(E_POINTER)?.cast()
    }

    /// The taskbar window `element` is in: the root of the tree knows it.
    fn window_of(&self, element: InstanceHandle) -> Result<HWND> {
        let mut root = element;
        {
            let parents = lock(&self.walk.parents);
            // A tree is not deeper than it has elements.
            for _ in 0..parents.len() {
                match parents.get(&root) {
                    Some(parent) if *parent != 0 => root = *parent,
                    _ => break,
                }
            }
        }
        let source: IDesktopWindowXamlSourceNative = self.element(root)?;
        let mut window = HWND::default();
        // SAFETY: `window` lives for the call.
        unsafe { source.get_WindowHandle(&mut window) }.ok()?;
        // SAFETY: Any window handle is allowed.
        let window = unsafe { GetAncestor(window, GA_ROOT) };
        if window.0.is_null() {
            return Err(E_FAIL.into());
        }
        Ok(window)
    }
}

impl IVisualTreeServiceCallback_Impl for TreeWatcher_Impl {
    unsafe fn OnVisualTreeChange(
        &self,
        relation: ParentChildRelation,
        element: VisualElement,
        mutation: i32,
    ) -> HRESULT {
        if mutation != MUTATION_ADD {
            lock(&self.walk.parents).remove(&element.handle);
            return S_OK;
        }
        lock(&self.walk.parents).insert(element.handle, relation.parent);
        // SAFETY: The caller's strings are null or NUL-terminated and live for this call.
        let (is_rectangle, is_fill, is_stroke) = unsafe {
            (
                same(element.type_name, w!("Windows.UI.Xaml.Shapes.Rectangle")),
                same(element.name, w!("BackgroundFill")),
                same(element.name, w!("BackgroundStroke")),
            )
        };
        // What fails keeps the look Windows gave it.
        if is_rectangle && (is_fill || is_stroke) {
            let _ = self.set_rectangle(element.handle);
        }
        if is_rectangle && is_fill {
            let _ = self.set_panel(relation.parent);
        }
        S_OK
    }
}

impl IVisualTreeServiceCallback2_Impl for TreeWatcher_Impl {
    unsafe fn OnElementStateChanged(&self, _: InstanceHandle, _: i32, _: PCWSTR) -> HRESULT {
        S_OK
    }
}

/// A poisoned lock would mean a panic, which ends the process anyway.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An `IBrush` of one color. Must be made on the thread that uses it.
fn new_brush(color: Color) -> Result<IUnknown> {
    // SAFETY: The class exists wherever there is a XAML taskbar.
    let factory: ISolidColorBrushFactory =
        unsafe { RoGetActivationFactory(&HSTRING::from("Windows.UI.Xaml.Media.SolidColorBrush")) }?;
    let mut brush = None;
    // SAFETY: `brush` lives for the call and takes ownership of the reference.
    unsafe { factory.CreateInstanceWithColor(color, &mut brush) }.ok()?;
    let brush: crate::xaml_diagnostics::IBrush = brush.ok_or(E_POINTER)?.cast()?;
    Ok(brush.into())
}

/// # Safety
/// Both are null or point to NUL-terminated strings.
unsafe fn same(a: PCWSTR, b: PCWSTR) -> bool {
    // SAFETY: Not null when read, and NUL-terminated as this function requires.
    !a.is_null() && !b.is_null() && unsafe { a.as_wide() == b.as_wide() }
}

/// What Explorer creates from this library, and hands the diagnostics session to.
#[implement(IObjectWithSite)]
struct Tap;

impl IObjectWithSite_Impl for Tap_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        let Some(site) = site.as_ref() else {
            return Ok(());
        };
        let diagnostics: IXamlDiagnostics = site.cast()?;
        let service: IVisualTreeService = site.cast()?;
        let mut data = BSTR::new();
        // SAFETY: `data` lives for the call and takes ownership of the string.
        unsafe { diagnostics.GetInitializationData(&mut data) }.ok()?;
        let owner = Owner::open(&String::from_utf16_lossy(&data))?;
        let (diagnostics, service) = (Shared(diagnostics), Shared(service));
        // Registering here, on the thread of the taskbar, would block it for ever.
        thread::Builder::new()
            .name("frame-taskbar".into())
            .spawn(move || watch(diagnostics, &service, owner))
            .map_err(|_| E_FAIL)?;
        Ok(())
    }

    fn GetSite(&self, _: *const GUID, _: *mut *mut c_void) -> Result<()> {
        Err(E_FAIL.into())
    }
}

/// The process this is done for, and what it shares.
struct Owner {
    process: Handle,
    stop: Handle,
    changed: Handle,
    /// Keeps `colors` alive.
    _memory: Handle,
    colors: MEMORY_MAPPED_VIEW_ADDRESS,
}
// SAFETY: Handles and views belong to the process, not to a thread, and `colors` is only read, as
// atomics.
unsafe impl Send for Owner {}
// SAFETY: As above.
unsafe impl Sync for Owner {}

impl Owner {
    fn open(data: &str) -> Result<Self> {
        let (pid, name) = data.split_once(':').ok_or(E_FAIL)?;
        let pid = pid.parse().map_err(|_| E_FAIL)?;
        // SAFETY: Plain calls with strings that live as long; each handle has one owner.
        unsafe {
            let event = |kind: &str| {
                let name = HSTRING::from(format!("{name}-{kind}"));
                OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &name).map(Handle)
            };
            let process = Handle(OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?);
            let (stop, changed) = (event("stop")?, event("changed")?);
            let name = HSTRING::from(format!("{name}-colors"));
            let memory = Handle(OpenFileMappingW(FILE_MAP_READ.0, false, &name)?);
            let size = COLOR_SLOTS * size_of::<[u64; 2]>();
            let colors = MapViewOfFile(memory.0, FILE_MAP_READ, 0, 0, size);
            if colors.Value.is_null() {
                return Err(E_FAIL.into());
            }
            Ok(Self {
                process,
                stop,
                changed,
                _memory: memory,
                colors,
            })
        }
    }

    fn color_of(&self, window: HWND) -> Option<Color> {
        // SAFETY: The view has this size, is aligned to a page, and lives as long as `self`.
        let slots = unsafe {
            std::slice::from_raw_parts(self.colors.Value.cast::<[AtomicU64; 2]>(), COLOR_SLOTS)
        };
        let [_, color] = slots
            .iter()
            .find(|[w, _]| w.load(Ordering::Acquire) == window.0 as u64)?;
        let [b, g, r, a, ..] = color.load(Ordering::Acquire).to_le_bytes();
        Some(Color { a, r, g, b })
    }

    /// Waits until the tree must be walked again. Returns whether that is for the last time.
    fn wait(&self, look_again: bool) -> bool {
        let timeout = if look_again { LOOK_AGAIN_MS } else { INFINITE };
        // SAFETY: The handles are open as long as `self`.
        let woken = unsafe {
            WaitForMultipleObjects(
                &[self.process.0, self.stop.0, self.changed.0],
                false,
                timeout,
            )
        };
        woken != WAIT_TIMEOUT && woken.0 != WAIT_OBJECT_0.0 + 2
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: Mapped in `open` and not used after this.
        let _ = unsafe { UnmapViewOfFile(self.colors) };
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Its only owner closes it.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Keeps the backgrounds changed, also of taskbars that appear later, until `owner` is done.
fn watch(
    diagnostics: Shared<IXamlDiagnostics>,
    service: &Shared<IVisualTreeService>,
    owner: Owner,
) {
    // SAFETY: Paired with `CoUninitialize` below.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let walk = Arc::new(Walk {
        owner,
        restore: AtomicBool::new(false),
        parents: Mutex::default(),
        incomplete: AtomicBool::new(false),
    });
    let watcher: IVisualTreeServiceCallback2 = TreeWatcher {
        diagnostics,
        walk: Arc::clone(&walk),
    }
    .into();
    // Registering walks the whole tree, on the thread it belongs to, before it returns.
    // SAFETY: `watcher` lives until it is unregistered for the last time.
    let register = || unsafe { service.0.AdviseVisualTreeChange(watcher.as_raw()) }.is_ok();
    let unregister = || {
        // SAFETY: As above.
        let _ = unsafe { service.0.UnadviseVisualTreeChange(watcher.as_raw()) };
        lock(&walk.parents).clear();
    };
    let mut looks = 0;
    while register() {
        let incomplete = walk.incomplete.swap(false, Ordering::AcqRel);
        looks = if incomplete { looks + 1 } else { 0 };
        let look_again = incomplete && looks <= MAX_LOOKS;
        let stop = walk.owner.wait(look_again);
        unregister();
        if stop {
            walk.restore.store(true, Ordering::Release);
            if register() {
                unregister();
            }
            break;
        }
    }
    drop(watcher);
    if com.is_ok() {
        // SAFETY: Matches the call above.
        unsafe { CoUninitialize() };
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if iid.is_null() || object.is_null() {
            return Err(E_POINTER.into());
        }
        let tap: IUnknown = Tap.into();
        // SAFETY: Neither pointer is null, and both are valid as COM requires.
        unsafe { tap.query(iid, object) }.ok()
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// # Safety
/// The pointers are null or valid, as COM requires.
#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || iid.is_null() || object.is_null() {
        return E_POINTER;
    }
    // SAFETY: Not null, and valid as this function requires.
    if unsafe { *class } != CLSID_TASKBAR_TAP {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IUnknown = Factory.into();
    // SAFETY: As above.
    unsafe { factory.query(iid, object) }
}

/// Never: the thread started in `SetSite` runs code of this library.
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
