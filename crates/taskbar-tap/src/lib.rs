//! Makes the background of the Windows 11 taskbar see-through.
//!
//! The Windows 11 taskbar paints its background with XAML rectangles that cover what
//! `SetWindowCompositionAttribute` puts behind them. Only code inside Explorer can reach those, so
//! `frame-ui` has Explorer load this library through the documented XAML diagnostics entry point
//! (`InitializeXamlDiagnosticsEx`). While the process that asked for it runs, the rectangles have
//! an opacity of 0 and the empty panel around them has the color that process chose. No code is
//! hooked or patched, and both go back to how they were when that process ends, however it ends.
//!
//! The initialization data is `<process id>:<name>`. That process made these beforehand:
//! - the event `<name>-stop`, which ends the work sooner,
//! - the auto-reset event `<name>-changed`, set after the colors changed,
//! - the shared memory `<name>-colors`: 16 pairs of `u64`, each a taskbar window and
//!   its color as `0xAARRGGBB`. A window of 0 marks a free pair.
//!
//! A panic here would take Explorer down, so nothing in this crate may panic.
#![allow(
    linker_messages,
    reason = "the linker would have the exports of a COM library be private"
)]

#[cfg(windows)]
mod tap;
#[cfg(windows)]
mod xaml_diagnostics;
