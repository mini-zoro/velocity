//! What the user sees when an editor launch fails on Windows.
//!
//! `velocity.exe` is a GUI-subsystem program: it has no console, so an error
//! printed to stderr is lost, and the window is destroyed before it is shown.
//! A failed launch used to vanish without a trace. This module writes the error
//! to `startup.log` and shows it in a message box. It runs only after a failure;
//! a successful launch never reaches it.
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

/// Diagnostic log beside the run logs (`%LOCALAPPDATA%\Velocity\Logs` on Windows).
#[cfg(windows)]
pub(crate) const LOG_NAME: &str = "startup.log";

#[cfg(windows)]
static INTERACTIVE: AtomicBool = AtomicBool::new(false);

/// Marks this process as an interactive editor launch, whose failures the user
/// must see. Command-line tools and measurements keep reporting on stderr only.
#[cfg(windows)]
pub(crate) fn arm(interactive: bool) {
    INTERACTIVE.store(interactive, Ordering::Relaxed);
}

/// Records and shows a failure of an armed interactive launch.
#[cfg(windows)]
pub(crate) fn report(error: &str) {
    if !INTERACTIVE.load(Ordering::Relaxed) {
        return;
    }
    crate::report::append_diagnostics(LOG_NAME, &[format!("startup failed: {error}")]);
    let chinese = vel_i18n::system_languages()
        .first()
        .is_some_and(|tag| tag.to_ascii_lowercase().starts_with("zh"));
    let log = crate::report::diagnostics_directory().map(|dir| dir.join(LOG_NAME));
    show(&message(error, chinese, log.as_deref()));
}

#[cfg(windows)]
fn show(text: &str) {
    // The first paragraph is the heading; the rest is the detail under it.
    let (title, detail) = text.split_once("\n\n").unwrap_or((text, ""));
    if vel_platform::show_standalone_alert(title, detail, &["OK"]) {
        return;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Velocity"));
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the
    // call; a null owner makes this a standalone dialog.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        )
    };
}

/// The likely cause of a startup error, for a next step the user can take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hint {
    None,
    /// An earlier Velocity process holds the instance pipe but no longer answers.
    StuckInstance,
    /// The graphics adapter or driver could not create the DirectX 12 renderer.
    Graphics,
}

pub(crate) fn hint(error: &str) -> Hint {
    let lower = error.to_ascii_lowercase();
    if error.contains(crate::instance::DELIVERY_EXPIRED) || lower.contains("not responding") {
        Hint::StuckInstance
    } else if ["dx12", "adapter", "surface", "device"]
        .iter()
        .any(|word| lower.contains(word))
    {
        Hint::Graphics
    } else {
        Hint::None
    }
}

pub(crate) fn message(error: &str, chinese: bool, log: Option<&std::path::Path>) -> String {
    let (lead, stuck, graphics, saved) = if chinese {
        (
            "Velocity 无法启动。",
            "已有一个 Velocity 进程在运行但没有响应。请在任务管理器中结束 velocity.exe，然后重新打开 Velocity。",
            "Velocity 需要支持 DirectX 12 的显卡驱动。请从显卡厂商（Intel、AMD 或 NVIDIA）官网更新驱动后重试。",
            "详细信息已保存到：",
        )
    } else {
        (
            "Velocity could not start.",
            "Another Velocity process is running but not responding. End velocity.exe in Task Manager, then open Velocity again.",
            "Velocity needs a DirectX 12 graphics driver. Update the driver from the graphics vendor (Intel, AMD or NVIDIA), then try again.",
            "Details were saved to:",
        )
    };
    let mut text = format!("{lead}\n\n{error}");
    match hint(error) {
        Hint::StuckInstance => text.push_str(&format!("\n\n{stuck}")),
        Hint::Graphics => text.push_str(&format!("\n\n{graphics}")),
        Hint::None => {}
    }
    if let Some(log) = log {
        text.push_str(&format!("\n\n{saved}\n{}", log.display()));
    }
    text
}

/// The text of a panic payload caught at the top of `main`.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_name_the_cause_a_user_can_fix() {
        assert_eq!(hint(crate::instance::DELIVERY_EXPIRED), Hint::StuckInstance);
        assert_eq!(
            hint("the running editor is not responding"),
            Hint::StuckInstance
        );
        for error in [
            "DX12 adapter (hardware or software): no suitable adapter",
            "no DX12 surface configuration",
            "Parent device is lost",
        ] {
            assert_eq!(hint(error), Hint::Graphics, "{error}");
        }
        assert_eq!(hint("Access is denied. (os error 5)"), Hint::None);
    }

    #[test]
    fn message_carries_error_hint_and_log_in_the_user_language() {
        let log = std::path::Path::new(r"C:\Users\a\AppData\Local\Velocity\Logs\startup.log");
        let english = message("no DX12 surface configuration", false, Some(log));
        assert!(english.starts_with("Velocity could not start."));
        assert!(english.contains("no DX12 surface configuration"));
        assert!(english.contains("DirectX 12 graphics driver"));
        assert!(english.ends_with(&log.display().to_string()));
        let chinese = message(crate::instance::DELIVERY_EXPIRED, true, None);
        assert!(chinese.starts_with("Velocity 无法启动。"));
        assert!(chinese.contains("任务管理器"));
        assert!(!chinese.contains("详细信息"));
        assert_eq!(message("x", false, None), "Velocity could not start.\n\nx");
    }

    #[test]
    fn panic_messages_come_from_str_and_string_payloads() {
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&String::from("bang")), "bang");
        assert_eq!(panic_message(&7_u8), "unknown panic");
    }
}
