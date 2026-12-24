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

use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{SetLastError, ERROR_SUCCESS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KillTimer, PeekMessageW, PostQuitMessage,
    SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSG, PM_REMOVE, WH_KEYBOARD_LL,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::{last_os_error, WinError};
use crate::hook_session::{HookSession, HookSessionError, HOOK_SESSION_GATE};

/// Значение `nCode`, при котором callback получает событие клавиатуры.
/// При `nCode < 0` событие нужно только передать дальше.
const HC_ACTION: i32 = 0;

/// Максимум для `SetTimer` (`USER_TIMER_MAXIMUM`), миллисекунды.
const MAX_TIMER_MS: u128 = 0x7FFF_FFFF;

/// Интервал между повторными попытками снять hook после ошибки.
const UNHOOK_RETRY_INTERVAL_MS: u32 = 100;

/// Верхняя граница сообщений, обрабатываемых за один неблокирующий опрос
/// fallback-цикла без retry-таймера.
const MAX_FALLBACK_MESSAGES_PER_POLL: usize = 64;

static KEY_DOWN: AtomicU64 = AtomicU64::new(0);
static KEY_UP: AtomicU64 = AtomicU64::new(0);
static SYS_KEY_DOWN: AtomicU64 = AtomicU64::new(0);
static SYS_KEY_UP: AtomicU64 = AtomicU64::new(0);

/// Отметка таймера: пора повторить попытку снять hook. Это только
/// скалярный флаг для пробуждения message loop, не контекст callback.
static RETRY_UNHOOK_DUE: AtomicBool = AtomicBool::new(false);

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
/// Блокирует вызывающий поток на всё время работы. При ошибке
/// `UnhookWindowsHookEx` шлюз переходит в `Poisoned`, а поток продолжает
/// прокачивать сообщения и повторять попытку снятия, пока снятие не будет
/// подтверждено. При ошибке `KillTimer` шлюз также переходит в `Poisoned`,
/// чтобы оставшийся quit-таймер не мог завершить следующую сессию. Если
/// процесс завершится аварийно, Windows снимет hook сама.
pub fn run_keyboard_hook_diagnostic(duration: Duration) -> Result<KeyboardEventCounts, WinError> {
    let session = HOOK_SESSION_GATE.try_acquire().map_err(session_error)?;
    reset_counters();

    let mut hook = HookGuard::install(session)?;
    match catch_unwind(AssertUnwindSafe(|| run_hook_lifecycle(&mut hook, duration))) {
        Ok(result) => result,
        Err(payload) => resume_unwind_after_hook_panic(payload, &mut hook),
    }
}

fn run_hook_lifecycle(
    hook: &mut HookGuard<'_>,
    duration: Duration,
) -> Result<KeyboardEventCounts, WinError> {
    let run_outcome = run_hook_session(duration);
    if run_outcome.timer_stop_failed {
        // Оставшийся quit-таймер мог бы завершить следующую сессию, поэтому
        // новая hook-сессия в этом процессе запрещается.
        hook.poison_session();
    }

    match hook.unhook() {
        Ok(()) => match run_outcome.result {
            Ok(()) => Ok(finish_after_confirmed_unhook(hook, snapshot_counters)),
            Err(error) => {
                // HHOOK уже снят; при ошибке KillTimer сессия уже Poisoned.
                hook.finish_session();
                Err(error)
            }
        },
        Err(unhook_error) => {
            recover_unhook(hook);
            match run_outcome.result {
                Ok(()) => Err(unhook_error),
                Err(run_error) => Err(WinError {
                    message: format!("{run_error}; снятие hook также не удалось: {unhook_error}"),
                }),
            }
        }
    }
}

struct HookRunOutcome {
    result: Result<(), WinError>,
    timer_stop_failed: bool,
}

/// Снимает snapshot после подтверждённого `UnhookWindowsHookEx` и только затем
/// освобождает сессию (`Running -> Idle`). Пока счётчики читаются, шлюз ещё
/// удерживается, поэтому новая сессия не может сбросить их между шагами.
fn finish_after_confirmed_unhook(
    hook: &mut HookGuard<'_>,
    snapshot: impl FnOnce() -> KeyboardEventCounts,
) -> KeyboardEventCounts {
    debug_assert!(
        hook.hook.is_none(),
        "snapshot допустим только после подтверждённого снятия hook"
    );
    let counts = snapshot();
    hook.finish_session();
    counts
}

fn run_hook_session(duration: Duration) -> HookRunOutcome {
    let mut timer = match TimerGuard::start(duration) {
        Ok(timer) => timer,
        Err(error) => {
            return HookRunOutcome {
                result: Err(error),
                timer_stop_failed: false,
            };
        }
    };
    let pump_result = pump_messages();
    let stop_result = timer.stop();
    let timer_stop_failed = stop_result.is_err();
    let result = match (pump_result, stop_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(run_error), Err(stop_error)) => Err(WinError {
            message: format!("{run_error}; остановка таймера также не удалась: {stop_error}"),
        }),
    };
    HookRunOutcome {
        result,
        timer_stop_failed,
    }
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

/// Callback таймера повторных попыток: только выставляет атомарный флаг.
/// Само снятие hook выполняется в message loop вне callback.
unsafe extern "system" fn retry_unhook_timer_proc(
    _hwnd: HWND,
    _message: u32,
    _id: usize,
    _time: u32,
) {
    RETRY_UNHOOK_DUE.store(true, Ordering::Release);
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

/// Прокачивает сообщения, пока retry-таймер не выставит `RETRY_UNHOOK_DUE`.
/// `WM_QUIT` поглощается (`GetMessageW` возвращает `0`): recovery не должен
/// завершать поток, пока hook потенциально активен.
fn pump_until_retry() -> Result<(), WinError> {
    let mut msg = MSG::default();
    loop {
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match status.0 {
            0 => {}
            -1 => return Err(last_os_error("GetMessageW")),
            _ => {
                unsafe { DispatchMessageW(&msg) };
            }
        }
        if RETRY_UNHOOK_DUE.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
    }
}

/// Неблокирующе обрабатывает доступные сообщения потока (не более
/// `MAX_FALLBACK_MESSAGES_PER_POLL`), чтобы fallback без retry-таймера не
/// зависел от блокирующего `GetMessageW`.
///
/// `WM_QUIT` поглощается: recovery не должен завершать поток, пока hook
/// потенциально активен. Ненулевой код последней ошибки при `FALSE` от
/// `PeekMessageW` возвращается как ошибка Win32.
fn pump_available_messages() -> Result<(), WinError> {
    let mut msg = MSG::default();
    for _ in 0..MAX_FALLBACK_MESSAGES_PER_POLL {
        unsafe { SetLastError(ERROR_SUCCESS) };
        let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
        if has_message.0 == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                return Err(WinError {
                    message: format!("PeekMessageW: {error}"),
                });
            }
            return Ok(());
        }
        if msg.message == WM_QUIT {
            continue;
        }
        unsafe { DispatchMessageW(&msg) };
    }
    Ok(())
}

/// Ждёт очередной попытки по retry-таймеру. При ошибке `GetMessageW` делает
/// ограниченную паузу, чтобы не крутиться плотным циклом.
fn wait_with_timer() -> Result<(), WinError> {
    match pump_until_retry() {
        Ok(()) => Ok(()),
        Err(error) => {
            std::thread::sleep(Duration::from_millis(u64::from(UNHOOK_RETRY_INTERVAL_MS)));
            Err(error)
        }
    }
}

/// Fallback без retry-таймера: неблокирующе прокачивает доступные сообщения
/// и делает ограниченную паузу перед следующей попыткой.
fn wait_without_timer() -> Result<(), WinError> {
    let result = pump_available_messages();
    std::thread::sleep(Duration::from_millis(u64::from(UNHOOK_RETRY_INTERVAL_MS)));
    result
}

fn api_error(what: &str, error: windows::core::Error) -> WinError {
    WinError {
        message: format!("{what}: {error}"),
    }
}

fn session_error(error: HookSessionError) -> WinError {
    let message = match error {
        HookSessionError::AlreadyRunning => "диагностика hook уже выполняется в этом процессе",
        HookSessionError::Poisoned => {
            "снятие предыдущего hook завершилось ошибкой; новые сессии hook запрещены до завершения процесса"
        }
    };
    WinError {
        message: message.to_string(),
    }
}

/// Владеет установленным hook и подтверждением активной hook-сессии.
/// Снимает hook при `Drop`, если это не сделано явно; шлюз освобождает
/// только явное завершение сессии после подтверждённого снятия.
struct HookGuard<'a> {
    hook: Option<HHOOK>,
    session: Option<HookSession<'a>>,
}

impl<'a> HookGuard<'a> {
    fn install(session: HookSession<'a>) -> Result<Self, WinError> {
        // `hmod = None`: callback находится в коде самого процесса.
        // `dwThreadId = 0`: глобальный hook, обязательный для WH_KEYBOARD_LL.
        let hook = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) }
        {
            Ok(hook) => hook,
            Err(error) => {
                session.cancel_before_hook_installed();
                return Err(api_error("SetWindowsHookExW (WH_KEYBOARD_LL)", error));
            }
        };
        Ok(Self {
            hook: Some(hook),
            session: Some(session),
        })
    }

    fn unhook(&mut self) -> Result<(), WinError> {
        self.unhook_with(|hook| unsafe { UnhookWindowsHookEx(hook) })
    }

    /// Общий путь снятия hook; `unhook` подставляет Win32-вызов, тесты —
    /// минимальную подмену ошибки `UnhookWindowsHookEx`.
    ///
    /// Успех очищает только `HHOOK`: сессия остаётся `Running` до явного
    /// `finish_session` после snapshot/завершения lifecycle. Ошибка сразу
    /// переводит сессию в `Poisoned` и сохраняет `HHOOK`.
    fn unhook_with<F>(&mut self, mut unhook: F) -> Result<(), WinError>
    where
        F: FnMut(HHOOK) -> windows::core::Result<()>,
    {
        let Some(hook) = self.hook else {
            return Ok(());
        };
        match unhook(hook) {
            Ok(()) => {
                self.hook = None;
                Ok(())
            }
            Err(error) => {
                self.poison_session();
                Err(api_error("UnhookWindowsHookEx", error))
            }
        }
    }

    fn poison_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.poison();
        }
    }

    fn finish_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.finish_after_snapshot();
        }
    }
}

impl Drop for HookGuard<'_> {
    fn drop(&mut self) {
        // Одна финальная попытка. При ошибке `unhook_with` уже переводит
        // сессию в `Poisoned`; при успехе оставшийся armed-токен при
        // уничтожении поля также переведёт `Running` в `Poisoned`, поэтому
        // `Drop` никогда не освобождает шлюз в `Idle`.
        let _ = self.unhook();
    }
}

/// Повторяет снятие hook, продолжая прокачивать сообщения потока.
///
/// Пока retry-таймер доступен, попытки разнесены его callback'ом; если
/// создать таймер не удалось, доступные сообщения обрабатываются
/// неблокирующим `PeekMessageW`, после чего выполняется ограниченная пауза.
/// Создание retry-таймера повторяется на каждой итерации. Функция возвращает
/// управление только после подтверждённого снятия hook.
fn recover_unhook(hook: &mut HookGuard<'_>) {
    recover_unhook_with(
        hook,
        |hook| hook.unhook(),
        || TimerGuard::start_retry_attempts().ok(),
        wait_with_timer,
        wait_without_timer,
    );
}

fn recover_unhook_with<'a, U, S, WT, WF>(
    hook: &mut HookGuard<'a>,
    mut try_unhook: U,
    mut start_timer: S,
    mut wait_timer: WT,
    mut wait_fallback: WF,
) where
    U: FnMut(&mut HookGuard<'a>) -> Result<(), WinError>,
    S: FnMut() -> Option<TimerGuard>,
    WT: FnMut() -> Result<(), WinError>,
    WF: FnMut() -> Result<(), WinError>,
{
    let mut retry_timer = None;
    loop {
        if try_unhook(hook).is_ok() {
            drop(retry_timer);
            return;
        }

        if retry_timer.is_none() {
            retry_timer = start_timer();
        }
        RETRY_UNHOOK_DUE.store(false, Ordering::Release);
        if retry_timer.is_some() {
            // Ошибка GetMessageW: ограниченная пауза уже выполнена, повтор
            // попытки снять hook продолжается.
            let _ = wait_timer();
        } else {
            // Ошибка PeekMessageW: ограниченная пауза уже выполнена, повтор
            // попытки снять hook и создать таймер продолжается.
            let _ = wait_fallback();
        }
    }
}

fn cleanup_hook_after_panic_with<'a, U, S, WT, WF>(
    hook: &mut HookGuard<'a>,
    try_unhook: U,
    start_timer: S,
    wait_timer: WT,
    wait_fallback: WF,
) where
    U: FnMut(&mut HookGuard<'a>) -> Result<(), WinError>,
    S: FnMut() -> Option<TimerGuard>,
    WT: FnMut() -> Result<(), WinError>,
    WF: FnMut() -> Result<(), WinError>,
{
    recover_unhook_with(hook, try_unhook, start_timer, wait_timer, wait_fallback);
    // Паника прерывает штатный lifecycle: даже после подтверждённого снятия
    // hook сессия не возвращается в Idle, а фиксируется как Poisoned.
    hook.poison_session();
}

fn resume_unwind_after_hook_panic(payload: Box<dyn Any + Send>, hook: &mut HookGuard<'_>) -> ! {
    resume_unwind_after_hook_panic_with(
        payload,
        hook,
        |hook| hook.unhook(),
        || TimerGuard::start_retry_attempts().ok(),
        wait_with_timer,
        wait_without_timer,
    )
}

fn resume_unwind_after_hook_panic_with<'a, U, S, WT, WF>(
    payload: Box<dyn Any + Send>,
    hook: &mut HookGuard<'a>,
    try_unhook: U,
    start_timer: S,
    wait_timer: WT,
    wait_fallback: WF,
) -> !
where
    U: FnMut(&mut HookGuard<'a>) -> Result<(), WinError>,
    S: FnMut() -> Option<TimerGuard>,
    WT: FnMut() -> Result<(), WinError>,
    WF: FnMut() -> Result<(), WinError>,
{
    cleanup_hook_after_panic_with(hook, try_unhook, start_timer, wait_timer, wait_fallback);
    resume_unwind(payload)
}

/// Потоковый таймер без окна: по истечении времени завершает message loop
/// либо будит его для повторной попытки снять hook.
struct TimerGuard {
    id: Option<usize>,
}

impl TimerGuard {
    fn start(duration: Duration) -> Result<Self, WinError> {
        let millis = duration.as_millis().clamp(1, MAX_TIMER_MS) as u32;
        Self::start_millis(millis, quit_timer_proc)
    }

    fn start_retry_attempts() -> Result<Self, WinError> {
        Self::start_millis(UNHOOK_RETRY_INTERVAL_MS, retry_unhook_timer_proc)
    }

    fn start_millis(
        millis: u32,
        callback: unsafe extern "system" fn(HWND, u32, usize, u32),
    ) -> Result<Self, WinError> {
        let id = unsafe { SetTimer(None, 0, millis, Some(callback)) };
        if id == 0 {
            return Err(last_os_error("SetTimer"));
        }
        Ok(Self { id: Some(id) })
    }

    fn stop(&mut self) -> Result<(), WinError> {
        self.stop_with(|id| unsafe { KillTimer(None, id) })
    }

    fn stop_with<F>(&mut self, kill: F) -> Result<(), WinError>
    where
        F: FnOnce(usize) -> windows::core::Result<()>,
    {
        let Some(id) = self.id else {
            return Ok(());
        };
        match kill(id) {
            Ok(()) => {
                self.id = None;
                Ok(())
            }
            // Идентификатор сохраняется: таймер не считается остановленным,
            // и вызывающий код может повторить попытку.
            Err(error) => Err(api_error("KillTimer", error)),
        }
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        if self.id.is_some() {
            // Последняя попытка без возврата ошибки. Штатная ошибка основного
            // таймера уже переводит сессию в Poisoned, retry-таймер существует
            // только при уже Poisoned шлюзе, а panic-cleanup также переводит
            // сессию в Poisoned. Поэтому оставшийся таймер не может завершить
            // следующую hook-сессию.
            let _ = self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::UI::WindowsAndMessaging::HHOOK;

    use super::{
        cleanup_hook_after_panic_with, finish_after_confirmed_unhook, recover_unhook_with,
        resume_unwind_after_hook_panic_with, HookGuard, KeyboardEventCounts, TimerGuard,
    };
    use crate::hook_session::{HookSessionError, HookSessionGate, HookSessionState};

    fn fake_guard(gate: &HookSessionGate) -> ManuallyDrop<HookGuard<'_>> {
        let session = gate.try_acquire().expect("тестовая сессия");
        ManuallyDrop::new(HookGuard {
            hook: Some(HHOOK(0x1234usize as *mut c_void)),
            session: Some(session),
        })
    }

    fn fake_win32_error() -> windows::core::Error {
        windows::core::Error::new(E_FAIL, "mock Win32 failure")
    }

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

    #[test]
    fn gate_stays_running_between_unhook_and_snapshot_then_reaches_idle() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);
        assert_eq!(gate.state(), HookSessionState::Running);
        assert!(guard.hook.is_some());

        guard.unhook_with(|_| Ok(())).expect("успешное снятие hook");

        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Running);

        let snapshot_gate_state = Cell::new(None);
        let counts = finish_after_confirmed_unhook(&mut guard, || {
            snapshot_gate_state.set(Some(gate.state()));
            KeyboardEventCounts {
                key_down: 3,
                ..Default::default()
            }
        });

        // Во время snapshot шлюз ещё удерживается, но после lifecycle — Idle.
        assert_eq!(snapshot_gate_state.get(), Some(HookSessionState::Running));
        assert_eq!(counts.key_down, 3);
        assert_eq!(gate.state(), HookSessionState::Idle);

        drop(ManuallyDrop::into_inner(guard));
        assert_eq!(gate.state(), HookSessionState::Idle);
    }

    #[test]
    fn failed_unhook_immediately_poisons_gate_and_retains_handle() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);

        let error = guard
            .unhook_with(|_| Err(fake_win32_error()))
            .expect_err("ошибка снятия должна вернуться");

        assert!(error.to_string().contains("UnhookWindowsHookEx"));
        assert!(guard.hook.is_some());
        assert!(guard.session.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn retry_after_unhook_error_clears_handle_but_gate_stays_poisoned() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);

        assert!(guard.unhook_with(|_| Err(fake_win32_error())).is_err());
        assert!(guard.hook.is_some());
        assert_eq!(gate.state(), HookSessionState::Poisoned);

        let retry = guard.unhook_with(|_| Ok(()));

        assert!(retry.is_ok());
        assert!(guard.hook.is_none());
        guard.finish_session();
        assert_eq!(gate.state(), HookSessionState::Poisoned);

        drop(ManuallyDrop::into_inner(guard));
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn dropping_guard_after_unhook_without_finish_poisons_gate() {
        let gate = HookSessionGate::new();
        let mut guard = ManuallyDrop::into_inner(fake_guard(&gate));

        guard.unhook_with(|_| Ok(())).expect("успешное снятие hook");
        assert_eq!(gate.state(), HookSessionState::Running);

        drop(guard);
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn retry_without_timer_uses_nonblocking_fallback_and_retries_timer_creation() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);
        let attempts = Cell::new(0usize);
        let start_timer_calls = Cell::new(0usize);
        let timer_waits = Cell::new(0usize);
        let fallback_waits = Cell::new(0usize);

        recover_unhook_with(
            &mut guard,
            |guard| {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt <= 2 {
                    guard.unhook_with(|_| Err(fake_win32_error()))
                } else {
                    assert!(guard.hook.is_some());
                    guard.unhook_with(|_| Ok(()))
                }
            },
            || {
                let call = start_timer_calls.get() + 1;
                start_timer_calls.set(call);
                // Первая попытка создать таймер не удалась, следующая — успешна.
                if call == 1 {
                    None
                } else {
                    Some(TimerGuard { id: None })
                }
            },
            || {
                timer_waits.set(timer_waits.get() + 1);
                assert_eq!(gate.state(), HookSessionState::Poisoned);
                Ok(())
            },
            || {
                fallback_waits.set(fallback_waits.get() + 1);
                assert_eq!(gate.state(), HookSessionState::Poisoned);
                Ok(())
            },
        );

        assert_eq!(attempts.get(), 3);
        assert_eq!(start_timer_calls.get(), 2);
        assert_eq!(fallback_waits.get(), 1);
        assert_eq!(timer_waits.get(), 1);
        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn failed_panic_cleanup_never_releases_gate() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);
        let attempts = Cell::new(0usize);
        let fallback_waits = Cell::new(0usize);

        cleanup_hook_after_panic_with(
            &mut guard,
            |guard| {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt == 1 {
                    guard.unhook_with(|_| Err(fake_win32_error()))
                } else {
                    assert_eq!(gate.state(), HookSessionState::Poisoned);
                    assert!(guard.hook.is_some());
                    guard.unhook_with(|_| Ok(()))
                }
            },
            || None,
            || panic!("wait_with_timer не должен вызываться без таймера"),
            || {
                fallback_waits.set(fallback_waits.get() + 1);
                assert_eq!(gate.state(), HookSessionState::Poisoned);
                Ok(())
            },
        );

        assert_eq!(attempts.get(), 2);
        assert_eq!(fallback_waits.get(), 1);
        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn panic_after_hook_install_runs_cleanup_before_unwind_resumes() {
        struct RecordDrop<'a>(&'a RefCell<Vec<&'static str>>);

        impl Drop for RecordDrop<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().push("unwind");
            }
        }

        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);
        let order = RefCell::new(Vec::new());

        let caught = catch_unwind(AssertUnwindSafe(|| -> () {
            let _drop = RecordDrop(&order);
            let payload = catch_unwind(AssertUnwindSafe(|| {
                panic!("симулированная паника после установки hook");
            }))
            .expect_err("panic должен быть перехвачен");
            order.borrow_mut().push("before_resume");
            resume_unwind_after_hook_panic_with(
                payload,
                &mut guard,
                |guard| {
                    order.borrow_mut().push("cleanup_unhook");
                    guard.unhook_with(|_| Ok(()))
                },
                || None,
                || panic!("wait_with_timer не должен вызываться"),
                || {
                    order.borrow_mut().push("fallback_wait");
                    Ok(())
                },
            );
        }));

        assert!(caught.is_err());
        assert_eq!(
            &*order.borrow(),
            &["before_resume", "cleanup_unhook", "unwind"]
        );
        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
    }

    #[test]
    fn kill_timer_error_is_reported_and_id_is_retained_for_retry() {
        let mut timer = ManuallyDrop::new(TimerGuard { id: Some(42) });

        let error = timer
            .stop_with(|_| Err(fake_win32_error()))
            .expect_err("ошибка KillTimer должна вернуться");

        assert!(error.to_string().contains("KillTimer"));
        assert_eq!(timer.id, Some(42));

        timer.stop_with(|_| Ok(())).expect("повторный KillTimer");
        assert_eq!(timer.id, None);
        assert!(timer
            .stop_with(|_| panic!("повторный KillTimer не нужен"))
            .is_ok());
    }

    #[test]
    fn timer_stop_failure_poisoned_session_stays_poisoned_after_unhook() {
        let gate = HookSessionGate::new();
        let mut guard = fake_guard(&gate);

        // Это действие lifecycle выполняет при ошибке KillTimer основного таймера.
        guard.poison_session();
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(guard.hook.is_some());

        guard.unhook_with(|_| Ok(())).expect("успешное снятие hook");
        guard.finish_session();

        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }
}
