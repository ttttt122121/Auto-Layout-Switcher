//! Диагностика безопасности элемента с фокусом (этап 2).
//!
//! HWND элемента с фокусом берётся из существующей [`foreground_info`]. Затем
//! читаются только имя класса окна (`GetClassNameW`) и, для стандартного
//! `EDIT`, стиль окна (`GetWindowLongPtrW(GWL_STYLE)`).
//!
//! Не читаются и не изменяются: текст элемента, заголовок окна, содержимое
//! полей. Сообщения окну не отправляются (`SendMessage`, `WM_GETTEXT`,
//! `EM_*` не используются), буфер обмена и UI Automation не задействованы.

use std::ffi::c_void;

use als_core::focus::{classify_focus, is_standard_edit_class, FocusSafety};
use windows::Win32::Foundation::{SetLastError, ERROR_SUCCESS, HWND};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowLongPtrW, GWL_STYLE};

use super::{foreground_info, last_os_error, WinError};

/// Максимальная длина имени класса окна — 256 символов плюс завершающий ноль.
const CLASS_NAME_BUFFER_LEN: usize = 257;

/// Итог диагностики элемента с фокусом.
pub struct FocusSafetyReport {
    /// Итоговое состояние. `Unknown`, если что-либо не удалось определить.
    pub safety: FocusSafety,
    /// HWND элемента с фокусом, если он получен.
    pub focus_hwnd: Option<u64>,
    /// Имя класса окна, если оно получено.
    pub class_name: Option<String>,
    /// Стиль окна. Читается только для стандартного `EDIT`.
    pub style: Option<u32>,
    /// Причина недоступности сведений, если вызов Windows API не удался.
    pub note: Option<String>,
}

/// Определяет состояние элемента с фокусом. Ошибки Windows API не
/// возвращаются наружу, а превращаются в `Unknown` с пояснением в `note`.
pub fn focus_safety() -> FocusSafetyReport {
    let mut report = FocusSafetyReport {
        safety: FocusSafety::Unknown,
        focus_hwnd: None,
        class_name: None,
        style: None,
        note: None,
    };

    let info = match foreground_info() {
        Ok(Some(info)) => info,
        Ok(None) => {
            report.note = Some("foreground-окна нет".to_string());
            return report;
        }
        Err(error) => {
            report.note = Some(error.to_string());
            return report;
        }
    };
    if let Some(error) = info.gui_thread_info_error {
        report.note = Some(error);
        return report;
    }
    let Some(raw_hwnd) = info.focus_hwnd else {
        report.note = Some("у потока foreground-окна нет элемента с фокусом".to_string());
        return report;
    };
    report.focus_hwnd = Some(raw_hwnd);
    let hwnd = hwnd_from_raw(raw_hwnd);

    match window_class_name(hwnd) {
        Ok(class_name) => report.class_name = Some(class_name),
        Err(error) => {
            report.note = Some(error.to_string());
            return report;
        }
    }

    // Стиль имеет смысл только для стандартного EDIT: бит 0x20 у других
    // классов означает другое, поэтому для них стиль не читается.
    if report
        .class_name
        .as_deref()
        .is_some_and(is_standard_edit_class)
    {
        match window_style(hwnd) {
            Ok(style) => report.style = Some(style),
            Err(error) => report.note = Some(error.to_string()),
        }
    }

    report.safety = classify_focus(report.class_name.as_deref(), report.style);
    report
}

fn hwnd_from_raw(raw: u64) -> HWND {
    HWND(raw as usize as *mut c_void)
}

fn window_class_name(hwnd: HWND) -> Result<String, WinError> {
    let mut buffer = [0u16; CLASS_NAME_BUFFER_LEN];
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if length <= 0 {
        return Err(last_os_error("GetClassNameW"));
    }
    let length = (length as usize).min(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..length]))
}

/// Читает `GWL_STYLE`. Результат 0 неоднозначен (пустой стиль или ошибка),
/// поэтому перед вызовом код ошибки сбрасывается и проверяется после него.
fn window_style(hwnd: HWND) -> Result<u32, WinError> {
    unsafe { SetLastError(ERROR_SUCCESS) };
    let value = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    if value == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(0) {
            return Err(WinError {
                message: format!("GetWindowLongPtrW (GWL_STYLE): {error}"),
            });
        }
    }
    // Стиль окна занимает младшие 32 бита.
    Ok(value as u32)
}
