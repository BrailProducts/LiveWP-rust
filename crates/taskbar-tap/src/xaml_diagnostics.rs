//! The parts of `xamlOM.h` and `Windows.UI.Xaml` used here, which the `windows` crate does not
//! have. Methods that are not called are declared without their arguments, only to keep their
//! place in the table; they must stay uncalled.
#![allow(non_snake_case, reason = "the names are those of the Windows headers")]

use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::core::{BSTR, HRESULT, IInspectable, IUnknown, PCWSTR, interface};

/// Identifies an object of the XAML tree within one diagnostics session.
pub type InstanceHandle = u64;

/// `VisualMutationType::Add`.
pub const MUTATION_ADD: i32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ParentChildRelation {
    pub parent: InstanceHandle,
    pub child: InstanceHandle,
    pub child_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SourceInfo {
    pub file_name: PCWSTR,
    pub line: u32,
    pub column: u32,
    pub char_position: u32,
    pub hash: PCWSTR,
}

/// The strings are `BSTR`s that belong to the caller.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VisualElement {
    pub handle: InstanceHandle,
    pub source: SourceInfo,
    pub type_name: PCWSTR,
    pub name: PCWSTR,
    pub num_children: u32,
}

#[interface("AA7A8931-80E4-4FEC-8F3B-553F87B4966E")]
pub unsafe trait IVisualTreeServiceCallback: IUnknown {
    fn OnVisualTreeChange(
        &self,
        relation: ParentChildRelation,
        element: VisualElement,
        mutation: i32,
    ) -> HRESULT;
}

#[interface("BAD9EB88-AE77-4397-B948-5FA2DB0A19EA")]
pub unsafe trait IVisualTreeServiceCallback2: IVisualTreeServiceCallback {
    fn OnElementStateChanged(
        &self,
        element: InstanceHandle,
        state: i32,
        context: PCWSTR,
    ) -> HRESULT;
}

/// Later methods of this interface are left out.
#[interface("A593B11A-D17F-48BB-8F66-83910731C8A5")]
pub unsafe trait IVisualTreeService: IUnknown {
    pub fn AdviseVisualTreeChange(&self, callback: *mut c_void) -> HRESULT;
    pub fn UnadviseVisualTreeChange(&self, callback: *mut c_void) -> HRESULT;
}

#[interface("18C9E2B6-3F43-4116-9F2B-FF935D7770D2")]
pub unsafe trait IXamlDiagnostics: IUnknown {
    fn GetDispatcher(&self) -> HRESULT;
    fn GetUiLayer(&self) -> HRESULT;
    fn GetApplication(&self) -> HRESULT;
    pub fn GetIInspectableFromHandle(
        &self,
        handle: InstanceHandle,
        instance: *mut Option<IInspectable>,
    ) -> HRESULT;
    fn GetHandleFromIInspectable(&self) -> HRESULT;
    fn HitTest(&self) -> HRESULT;
    fn RegisterInstance(&self) -> HRESULT;
    pub fn GetInitializationData(&self, data: *mut BSTR) -> HRESULT;
}

/// `Windows.UI.Xaml.IUIElement`; later methods are left out.
#[interface("676D0BE9-B65C-41C6-BA40-58CF87F201C1")]
pub unsafe trait IUIElement: IUnknown {
    // `IInspectable`, which it derives from.
    fn GetIids(&self) -> HRESULT;
    fn GetRuntimeClassName(&self) -> HRESULT;
    fn GetTrustLevel(&self) -> HRESULT;

    fn get_DesiredSize(&self) -> HRESULT;
    fn get_AllowDrop(&self) -> HRESULT;
    fn put_AllowDrop(&self) -> HRESULT;
    fn get_Opacity(&self) -> HRESULT;
    pub fn put_Opacity(&self, value: f64) -> HRESULT;
}

/// `Windows.UI.Xaml.Controls.IPanel`; later methods are left out.
#[interface("A50A4BBD-8361-469C-90DA-E9A40C7474DF")]
pub unsafe trait IPanel: IUnknown {
    // `IInspectable`, which it derives from.
    fn GetIids(&self) -> HRESULT;
    fn GetRuntimeClassName(&self) -> HRESULT;
    fn GetTrustLevel(&self) -> HRESULT;
    fn get_Children(&self) -> HRESULT;
    fn get_Background(&self) -> HRESULT;
    /// Takes an `IBrush`, or null for none.
    pub fn put_Background(&self, value: *mut c_void) -> HRESULT;
}

/// `Windows.UI.Xaml.Media.IBrush`; its methods are left out.
#[interface("8806A321-1E06-422C-A1CC-01696559E021")]
pub unsafe trait IBrush: IUnknown {}

/// `Windows.UI.Color`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Color {
    pub a: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// `Windows.UI.Xaml.Media.ISolidColorBrushFactory`.
#[interface("D935CE0C-86F5-4DA6-8A27-B1619EF7F92B")]
pub unsafe trait ISolidColorBrushFactory: IUnknown {
    // `IInspectable`, which it derives from.
    fn GetIids(&self) -> HRESULT;
    fn GetRuntimeClassName(&self) -> HRESULT;
    fn GetTrustLevel(&self) -> HRESULT;
    pub fn CreateInstanceWithColor(&self, color: Color, brush: *mut Option<IUnknown>) -> HRESULT;
}

/// From `windows.ui.xaml.hosting.desktopwindowxamlsource.h`.
#[interface("3CBCF1BF-2F76-4E9C-96AB-E84B37972554")]
pub unsafe trait IDesktopWindowXamlSourceNative: IUnknown {
    fn AttachToWindow(&self) -> HRESULT;
    pub fn get_WindowHandle(&self, window: *mut HWND) -> HRESULT;
}
