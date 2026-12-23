//! Диагностический прототип `WH_KEYBOARD_LL` (этап 1).
//!
//! Единственная цель: проверить, что процесс может установить низкоуровневый
//! клавиатурный hook, получать уведомления и корректно его снять.
//!
//! Приватность. Callback смотрит только на тип сообщения (`wParam`) и
//! увеличивает один из четырёх атомарных счётчиков. Указатель `lParam`
//! (`KBDLLHOOKSTRUCT`) не разыменовывается: виртуальные клавиши, scan codes,
//! флаги и время события не читаются. Ничего не сохраняется, кроме четырёх
//! чисел. Каждое событие безусловно передаётся дальше через `CallNextHookEx`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KillTimer, PostQuitMessage, SetTimer,
    SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::{last_os_error, WinError};

/// Значение `nCode`, при котором callback получает событие клавиатуры.
/// При `nCode < 0` событие нужно только передать дальше.
const HC_ACTION: i32 = 0;

/// Максимум для `SetTimer` (`USER_TIMER_MAXIMUM`), миллисекунды.
const MAX_TIMER_MS: u128 = 0x7FFF_FFFF;

static KEY_DOWN: AtomicU64 = AtomicU64::new(0);
static KEY_UP: AtomicU64 = AtomicU64::new(0);
static SYS_KEY_DOWN: AtomicU64 = AtomicU64::new(0);
static SYS_KEY_UP: AtomicU64 = AtomicU64::new(0);

/// Защита от одновременного запуска двух диагностик в одном процессе:
/// счётчики общие, поэтому второй параллельный запуск исказил бы результат.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Агрегированные счётчики событий по типу сообщения. Больше ничего не хранится.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyboardEventCounts {
    /// `WM_KEYDOWN`.
    pub key_down: u64,
    /// `WM_KEYUP`.
    pub key_up: u64,
    /// `WM_SYSKEYDOWN`.
    pub sys_key_down: u64,
    /// `WM_SYSKEYUP`.
    pub sys_key_up: u64,
}

impl KeyboardEventCounts {
    /// Общее число учтённых событий.
    pub fn total(&self) -> u64 {
        self.key_down
            .saturating_add(self.key_up)
            .saturating_add(self.sys_key_down)
            .saturating_add(self.sys_key_up)
    }
}

/// Устанавливает `WH_KEYBOARD_LL` на `duration`, прокачивает сообщения потока,
/// затем снимает hook и возвращает счётчики событий.
///
/// Блокирует вызывающий поток на всё время работы. Hook и таймер освобождаются
/// при любом выходе, в том числе при ошибке. Если процесс завершится аварийно,
/// Windows снимет hook сама.
pub fn run_keyboard_hook_diagnostic(duration: Duration) -> Result<KeyboardEventCounts, WinError> {
    let _running = RunGuard::acquire()?;
    reset_counters();

    let mut hook = HookGuard::install()?;
    let timer = TimerGuard::start(duration)?;
    pump_messages()?;

    // Сначала останавливаем таймер, затем снимаем hook: после `unhook`
    // callback больше не вызывается, и счётчики уже не меняются.
    drop(timer);
    hook.unhook()?;

    Ok(snapshot_counters())
}

fn reset_counters() {
    KEY_DOWN.store(0, Ordering::Relaxed);
    KEY_UP.store(0, Ordering::Relaxed);
    SYS_KEY_DOWN.store(0, Ordering::Relaxed);
    SYS_KEY_UP.store(0, Ordering::Relaxed);
}

fn snapshot_counters() -> KeyboardEventCounts {
    KeyboardEventCounts {
        key_down: KEY_DOWN.load(Ordering::Relaxed),
        key_up: KEY_UP.load(Ordering::Relaxed),
        sys_key_down: SYS_KEY_DOWN.load(Ordering::Relaxed),
        sys_key_up: SYS_KEY_UP.load(Ordering::Relaxed),
    }
}

/// Callback низкоуровневого клавиатурного hook.
///
/// Только инкремент атомарного счётчика и вызов `CallNextHookEx`: без
/// блокировок, ввода-вывода, выделения памяти и операций, способных вызвать
/// панику. `lParam` не читается, а лишь передаётся дальше как есть.
unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        let counter = match wparam.0 as u32 {
            WM_KEYDOWN => Some(&KEY_DOWN),
            WM_KEYUP => Some(&KEY_UP),
            WM_SYSKEYDOWN => Some(&SYS_KEY_DOWN),
            WM_SYSKEYUP => Some(&SYS_KEY_UP),
            _ => None,
        };
        if let Some(counter) = counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
    // Событие всегда передаётся дальше. Параметр `hhk` Windows игнорирует.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Callback таймера: завершает message loop, отправляя `WM_QUIT` текущему потоку.
unsafe extern "system" fn quit_timer_proc(_hwnd: HWND, _message: u32, _id: usize, _time: u32) {
    unsafe { PostQuitMessage(0) };
}

/// Message loop потока. LL hook вызывается системой только пока поток
/// обрабатывает сообщения. Возвращается после `WM_QUIT`.
fn pump_messages() -> Result<(), WinError> {
    let mut msg = MSG::default();
    loop {
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match status.0 {
            0 => return Ok(()),
            -1 => return Err(last_os_error("GetMessageW")),
            _ => {
                // `TranslateMessage` не вызывается: у потока нет окон, а
                // `WM_TIMER` с callback обрабатывается самим `DispatchMessageW`.
                unsafe { DispatchMessageW(&msg) };
            }
        }
    }
}

fn api_error(what: &str, error: windows::core::Error) -> WinError {
    WinError {
        message: format!("{what}: {error}"),
    }
}

/// Освобождает флаг `RUNNING` при любом выходе.
struct RunGuard;

impl RunGuard {
    fn acquire() -> Result<Self, WinError> {
        RUNNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| RunGuard)
            .map_err(|_| WinError {
                message: "диагностика hook уже выполняется в этом процессе".to_string(),
            })
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Владеет установленным hook. Снимает его при `Drop`, если это не сделано явно.
struct HookGuard {
    hook: Option<HHOOK>,
}

impl HookGuard {
    fn install() -> Result<Self, WinError> {
        // `hmod = None`: callback находится в коде самого процесса.
        // `dwThreadId = 0`: глобальный hook, обязательный для WH_KEYBOARD_LL.
        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) }
            .map_err(|error| api_error("SetWindowsHookExW (WH_KEYBOARD_LL)", error))?;
        Ok(Self { hook: Some(hook) })
    }

    fn unhook(&mut self) -> Result<(), WinError> {
        match self.hook.take() {
            Some(hook) => unsafe { UnhookWindowsHookEx(hook) }
                .map_err(|error| api_error("UnhookWindowsHookEx", error)),
            None => Ok(()),
        }
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        let _ = self.unhook();
    }
}

/// Потоковый таймер без окна: по истечении времени завершает message loop.
struct TimerGuard {
    id: usize,
}

impl TimerGuard {
    fn start(duration: Duration) -> Result<Self, WinError> {
        let millis = duration.as_millis().clamp(1, MAX_TIMER_MS) as u32;
        let id = unsafe { SetTimer(None, 0, millis, Some(quit_timer_proc)) };
        if id == 0 {
            return Err(last_os_error("SetTimer"));
        }
        Ok(Self { id })
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        let _ = unsafe { KillTimer(None, self.id) };
    }
}

#[cfg(test)]
mod tests {
    use super::KeyboardEventCounts;

    #[test]
    fn total_sums_all_event_types() {
        let counts = KeyboardEventCounts {
            key_down: 5,
            key_up: 3,
            sys_key_down: 1,
            sys_key_up: 1,
        };
        assert_eq!(counts.total(), 10);
    }

    #[test]
    fn total_saturates_instead_of_overflowing() {
        let counts = KeyboardEventCounts {
            key_down: u64::MAX,
            key_up: 1,
            sys_key_down: 1,
            sys_key_up: 1,
        };
        assert_eq!(counts.total(), u64::MAX);
    }
}
