//! Адаптер Windows API для диагностического прототипа.
//!
//! Весь `unsafe` проекта сосредоточен здесь. Крейт читает сведения о
//! раскладках и окне с фокусом и преобразует явно заданную клавишу. Модуль
//! [`hook`] содержит диагностический `WH_KEYBOARD_LL`, который только считает
//! события по типу сообщения. Модуль [`focus`] определяет по классу и стилю
//! окна, является ли элемент с фокусом защищённым полем пароля. Крейт не
//! отправляет ввод, не меняет раскладку и не читает заголовки окон, текст и
//! содержимое полей и коды нажатых клавиш.

#![cfg(windows)]

pub mod focus;
pub mod hook;

use std::fmt;
use std::mem::size_of;

use als_core::key::ScanCode;
use als_core::translate::{classify, TranslateError, TranslateOutcome, UNIT_BUFFER_LEN};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, MapVirtualKeyExW, ToUnicodeEx, HKL,
    MAPVK_VSC_TO_VK_EX,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};

/// Флаг `wFlags` функции `ToUnicodeEx` (бит 2, значение 4): не изменять
/// состояние клавиатуры, в том числе ожидающую мёртвую клавишу.
/// Поддерживается начиная с Windows 10 версии 1607.
const TO_UNICODE_DONT_CHANGE_STATE: u32 = 4;

/// Ошибка вызова Windows API с понятным текстом.
#[derive(Debug)]
pub struct WinError {
    message: String,
}

impl fmt::Display for WinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WinError {}

fn last_os_error(what: &str) -> WinError {
    WinError {
        message: format!("{what}: {}", std::io::Error::last_os_error()),
    }
}

fn hkl_raw(hkl: HKL) -> u64 {
    hkl.0 as usize as u64
}

fn hwnd_raw(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

/// Одна установленная входная раскладка. HKL сохраняется целиком.
pub struct InstalledLayout {
    index: usize,
    hkl: HKL,
}

impl InstalledLayout {
    /// Порядковый номер в списке, возвращённом Windows.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Полное значение HKL.
    pub fn raw(&self) -> u64 {
        hkl_raw(self.hkl)
    }
}

/// Возвращает все установленные раскладки через `GetKeyboardLayoutList`.
pub fn installed_layouts() -> Result<Vec<InstalledLayout>, WinError> {
    // Вызов без буфера возвращает число раскладок.
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count <= 0 {
        return Err(last_os_error(
            "GetKeyboardLayoutList (запрос числа раскладок)",
        ));
    }

    let mut buffer = vec![HKL(std::ptr::null_mut()); count as usize];
    let written = unsafe { GetKeyboardLayoutList(Some(buffer.as_mut_slice())) };
    if written <= 0 {
        return Err(last_os_error("GetKeyboardLayoutList (чтение списка)"));
    }
    buffer.truncate(written as usize);

    Ok(buffer
        .into_iter()
        .enumerate()
        .map(|(index, hkl)| InstalledLayout { index, hkl })
        .collect())
}

/// Сведения об окне переднего плана и элементе с фокусом.
/// Заголовки окон, введённый текст и содержимое полей не считываются.
pub struct ForegroundInfo {
    pub hwnd: u64,
    pub thread_id: u32,
    pub process_id: u32,
    /// HKL потока foreground-окна.
    pub foreground_thread_hkl: u64,
    /// HWND элемента с фокусом по `GetGUIThreadInfo`, если доступен.
    pub focus_hwnd: Option<u64>,
    pub focus_thread_id: Option<u32>,
    pub focus_process_id: Option<u32>,
    /// HKL потока, которому принадлежит элемент с фокусом.
    pub focus_thread_hkl: Option<u64>,
    /// Текст ошибки `GetGUIThreadInfo`, если вызов не удался.
    pub gui_thread_info_error: Option<String>,
}

/// Читает сведения о foreground-окне. `Ok(None)`, если такого окна нет.
pub fn foreground_info() -> Result<Option<ForegroundInfo>, WinError> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return Ok(None);
    }

    let mut process_id: u32 = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id as *mut u32)) };
    if thread_id == 0 {
        return Err(last_os_error("GetWindowThreadProcessId (foreground-окно)"));
    }
    let foreground_thread_hkl = hkl_raw(unsafe { GetKeyboardLayout(thread_id) });

    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut result = ForegroundInfo {
        hwnd: hwnd_raw(hwnd),
        thread_id,
        process_id,
        foreground_thread_hkl,
        focus_hwnd: None,
        focus_thread_id: None,
        focus_process_id: None,
        focus_thread_hkl: None,
        gui_thread_info_error: None,
    };

    match unsafe { GetGUIThreadInfo(thread_id, &mut info) } {
        Ok(()) => {
            if !info.hwndFocus.is_invalid() {
                result.focus_hwnd = Some(hwnd_raw(info.hwndFocus));

                let mut focus_process_id: u32 = 0;
                let focus_thread_id = unsafe {
                    GetWindowThreadProcessId(
                        info.hwndFocus,
                        Some(&mut focus_process_id as *mut u32),
                    )
                };
                if focus_thread_id != 0 {
                    result.focus_thread_id = Some(focus_thread_id);
                    result.focus_process_id = Some(focus_process_id);
                    result.focus_thread_hkl =
                        Some(hkl_raw(unsafe { GetKeyboardLayout(focus_thread_id) }));
                }
            }
        }
        Err(error) => {
            result.gui_thread_info_error = Some(format!("GetGUIThreadInfo: {error}"));
        }
    }

    Ok(Some(result))
}

/// Итог преобразования клавиши в одной раскладке.
pub enum KeyTranslation {
    /// `MapVirtualKeyEx` не сопоставила scan code виртуальной клавише.
    NoVirtualKey,
    /// `ToUnicodeEx` вернула корректный результат.
    Translated(TranslateOutcome),
    /// `ToUnicodeEx` вернула длину, не помещающуюся в буфер.
    Unexpected(TranslateError),
}

/// Результат для одной раскладки: виртуальная клавиша и преобразование.
pub struct LayoutKeyResult {
    pub virtual_key: Option<u32>,
    pub translation: KeyTranslation,
}

/// Преобразует физическую клавишу в символы для указанной раскладки.
///
/// `key_state` — массив состояния клавиатуры (см. `als_core::key::build_key_state`).
/// Состояние клавиатуры системы не изменяется благодаря флагу 4.
pub fn translate_scan_code(
    layout: &InstalledLayout,
    scan_code: ScanCode,
    extended: bool,
    key_state: &[u8; 256],
) -> LayoutKeyResult {
    let virtual_key = unsafe {
        MapVirtualKeyExW(
            scan_code.mapping_code(extended),
            MAPVK_VSC_TO_VK_EX,
            Some(layout.hkl),
        )
    };
    if virtual_key == 0 {
        return LayoutKeyResult {
            virtual_key: None,
            translation: KeyTranslation::NoVirtualKey,
        };
    }

    let mut buffer = [0u16; UNIT_BUFFER_LEN];
    let returned = unsafe {
        ToUnicodeEx(
            virtual_key,
            u32::from(scan_code.value()),
            key_state,
            &mut buffer,
            TO_UNICODE_DONT_CHANGE_STATE,
            Some(layout.hkl),
        )
    };

    let translation = match classify(returned, &buffer) {
        Ok(outcome) => KeyTranslation::Translated(outcome),
        Err(error) => KeyTranslation::Unexpected(error),
    };
    LayoutKeyResult {
        virtual_key: Some(virtual_key),
        translation,
    }
}
