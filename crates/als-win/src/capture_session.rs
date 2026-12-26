//! Capture-session инфраструктура Windows для `WH_KEYBOARD_LL` (D2.5.2B2/B3).
//!
//! Модуль создаёт отдельный installing hook thread, ограниченную SPSC-очередь
//! и владеет её концами по разные стороны:
//! * [`Producer`](als_core::queue::Producer) находится внутри
//!   [`CaptureCore`](als_core::capture::CaptureCore) в TLS hook-потока и
//!   доступен только callback на этом потоке;
//! * [`Consumer`] находится в возвращаемой [`CaptureSession`] и передаётся
//!   вызывающему коду, но никогда не доступен callback.
//!
//! Callback (B3) обрабатывает только `code == HC_ACTION`: проверяет TLS-контекст,
//! проверяет `lParam` на null и выравнивание и читает только `vkCode`,
//! `scanCode` и `flags` из `KBDLLHOOKSTRUCT`; поля `time` и `dwExtraInfo` не
//! читаются. Полный `wParam` передаётся в [`CaptureCore::on_event`], который
//! декодирует событие и публикует его в очередь. Некорректный указатель
//! фиксируется как внутренняя потеря ([`CaptureCore::mark_internal_loss`]).
//! Сбой доступа к TLS, отсутствие контекста или невозможность взять borrow
//! выставляют `CALLBACK_FAULT`; после подтверждённого снятия hook флаг
//! фиксируется как внутренняя потеря до построения отчёта. Каждый вызов
//! callback завершается ровно одним `CallNextHookEx` после освобождения
//! TLS-borrow.
//!
//! Все вызовы `SetWindowsHookExW` и `UnhookWindowsHookEx` выполняются только на
//! hook-потоке. Пока снятие hook не подтверждено, TLS-контекст и очередь не
//! освобождаются. Ошибка снятия переводит общий шлюз в `Poisoned`, сохраняет
//! ресурсы и повторяет попытки снятия на том же потоке. Явный [`CaptureSession::stop`]
//! синхронно ждёт подтверждённого окончания, а [`Drop`](CaptureSession::drop)
//! передаёт ожидание и [`Consumer`] фоновому reaper-потоку и не блокирует
//! вызывающий поток. Сессия использует общий [`HOOK_SESSION_GATE`] с
//! диагностическим hook.
//!
//! [`start_capture_with_worker`] объединяет capture-сессию с
//! [`CaptureWorker`](crate::capture_worker::CaptureWorker): [`Consumer`]
//! передаётся worker-потоку ровно один раз, а [`WorkerSession::stop`] и
//! reaper в `Drop` сначала дожидаются подтверждённого завершения hook-потока
//! и только затем останавливают и присоединяют worker. Producer остаётся
//! исключительно в TLS hook-потока и callback-у недоступны `Consumer` и
//! worker.

use std::cell::RefCell;
use std::io;
use std::mem::{align_of, ManuallyDrop};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use als_core::capture::{CaptureCore, CaptureStats};
use als_core::queue::{Consumer, QueueError};

use windows::Win32::Foundation::{
    SetLastError, ERROR_SUCCESS, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT,
    WH_KEYBOARD_LL, WM_QUIT,
};

use super::{last_os_error, WinError};
use crate::capture_worker::{CaptureWorker, WorkerOutput, WorkerReport};
use crate::hook_session::{HookSession, HookSessionError, HOOK_SESSION_GATE};

/// `nCode == HC_ACTION` означает, что callback получил событие.
const HC_ACTION: i32 = 0;

/// Интервал между повторными попытками снять hook после ошибки.
const UNHOOK_RETRY_INTERVAL_MS: u64 = 100;

/// Максимум сообщений, обрабатываемых за один неблокирующий опрос.
const MAX_MESSAGES_PER_POLL: usize = 64;

/// Максимальная пауза ожидания сообщения при проверке флага остановки.
const STOP_WAIT_MS: u32 = 10;

/// Результат нормального завершения сессии.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureReport {
    stats: CaptureStats,
    terminal: bool,
}

impl CaptureReport {
    /// Агрегированные счётчики, снятые после подтверждённого снятия hook.
    pub fn stats(&self) -> &CaptureStats {
        &self.stats
    }

    /// Итоговое терминальное состояние очереди (переполнение, потеря или
    /// внутренняя потеря).
    pub fn is_terminal(&self) -> bool {
        self.terminal
    }
}

/// Запущенная capture-сессия. Владеет [`Consumer`] очереди и hook-потоком.
///
/// Сессия не клонируется. `stop` синхронно завершает message loop, снимает hook
/// на installing thread и дожидается завершения потока. `Drop` запускает то же
/// завершение, но передаёт ожидание потока и [`Consumer`] reaper-потоку и
/// возвращает управление, не блокируясь на join.
pub struct CaptureSession {
    inner: Option<CaptureSessionInner>,
}

impl CaptureSession {
    /// Доступ к consumer-у очереди для будущего worker-а и проверок.
    ///
    /// Callback hook никогда не получает этот объект: он работает только с
    /// producer-ом в TLS своего потока.
    pub fn consumer_mut(&mut self) -> &mut Consumer {
        match self.inner.as_mut() {
            Some(inner) => &mut inner.consumer,
            None => unreachable!("capture-сессия уже остановлена"),
        }
    }

    /// Останавливает message loop, снимает hook и дожидается завершения потока.
    ///
    /// Возвращает агрегированный отчёт и итоговое терминальное состояние
    /// очереди. Ошибка снятия hook переводит шлюз в `Poisoned`, сохраняет
    /// ресурсы до подтверждённого снятия и возвращается как ошибка.
    pub fn stop(mut self) -> Result<CaptureReport, WinError> {
        match self.inner.take() {
            Some(inner) => inner.finish(),
            None => Err(WinError {
                message: "capture-сессия уже остановлена".to_string(),
            }),
        }
    }

    /// Извлекает владение hook-потоком и [`Consumer`] для передачи worker-у.
    fn into_parts(mut self) -> CaptureSessionParts {
        let inner = self
            .inner
            .take()
            .expect("capture-сессия должна быть активной");
        CaptureSessionParts {
            consumer: inner.consumer,
            stop: inner.stop,
            join: inner
                .join
                .expect("активная capture-сессия должна владеть hook-потоком"),
        }
    }
}

struct CaptureSessionParts {
    consumer: Consumer,
    stop: Arc<AtomicBool>,
    join: JoinHandle<HookThreadResult>,
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.finish_in_background();
        }
    }
}

/// Итоговый отчёт [`WorkerSession`]: результат hook-сессии и worker-а.
#[derive(Debug)]
pub struct WorkerSessionReport {
    capture: Result<CaptureReport, WinError>,
    worker: WorkerReport,
}

impl WorkerSessionReport {
    /// Результат hook-сессии (статистика и терминальное состояние либо ошибка
    /// снятия hook/потока).
    pub fn capture(&self) -> Result<CaptureReport, &WinError> {
        match &self.capture {
            Ok(report) => Ok(*report),
            Err(error) => Err(error),
        }
    }

    /// Успешный отчёт hook-сессии, если он есть.
    pub fn capture_report(&self) -> Option<CaptureReport> {
        match &self.capture {
            Ok(report) => Some(*report),
            Err(_) => None,
        }
    }

    /// Ошибка hook-сессии, если она есть.
    pub fn capture_error(&self) -> Option<&WinError> {
        self.capture.as_ref().err()
    }

    /// Отчёт worker-потока.
    pub fn worker(&self) -> &WorkerReport {
        &self.worker
    }

    /// Разбирает отчёт на результат hook-сессии и отчёт worker-а.
    pub fn into_parts(self) -> (Result<CaptureReport, WinError>, WorkerReport) {
        (self.capture, self.worker)
    }
}

/// Запущенная capture-сессия с worker-потоком обработки очереди.
///
/// Владеет hook-потоком, [`Consumer`] (переданным и принадлежащим
/// worker-потоку) и worker-потоком. `stop` синхронно останавливает hook-поток и
/// только после подтверждённого снятия hook останавливает и присоединяет
/// worker. `Drop` передаёт оба потока reaper-потоку и возвращает управление.
pub struct WorkerSession {
    inner: Option<WorkerSessionInner>,
}

impl WorkerSession {
    /// Останавливает hook-поток, дожидается подтверждённого снятия hook, затем
    /// останавливает worker, будит его и дожидается завершения обоих потоков.
    ///
    /// Ожидающие в очереди события после остановки могут не обрабатываться.
    pub fn stop(mut self) -> Result<WorkerSessionReport, WinError> {
        match self.inner.take() {
            Some(inner) => Ok(inner.finish()),
            None => Err(WinError {
                message: "worker-сессия уже остановлена".to_string(),
            }),
        }
    }
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.finish_in_background();
        }
    }
}

struct WorkerSessionInner {
    stop: Arc<AtomicBool>,
    join: JoinHandle<HookThreadResult>,
    worker: CaptureWorker,
}

impl WorkerSessionInner {
    fn finish(self) -> WorkerSessionReport {
        self.stop.store(true, Ordering::Release);
        // Сначала hook-поток должен подтвердить снятие hook. Только после его
        // завершения можно останавливать worker и освобождать Consumer.
        let capture = join_hook_thread(self.join);
        self.worker.stop();
        let worker = self.worker.join();
        WorkerSessionReport { capture, worker }
    }

    fn finish_in_background(self) {
        self.stop.store(true, Ordering::Release);
        // При ошибке создания reaper-потока join hook-потока и worker
        // удерживаются (ManuallyDrop) и не освобождаются, пока hook может быть
        // активен.
        let _ = spawn_worker_reaper(self.join, self.worker);
    }
}

struct CaptureSessionInner {
    consumer: Consumer,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<HookThreadResult>>,
}

impl CaptureSessionInner {
    fn finish(mut self) -> Result<CaptureReport, WinError> {
        self.stop.store(true, Ordering::Release);
        let result = match self.join.take() {
            Some(join) => join_hook_thread(join),
            None => Err(WinError {
                message: "поток capture hook уже завершён".to_string(),
            }),
        };
        // Consumer освобождается после завершения потока и подтверждённого
        // снятия hook; callback никогда не имел к нему доступа.
        drop(self.consumer);
        result
    }

    fn finish_in_background(mut self) {
        self.stop.store(true, Ordering::Release);
        match self.join.take() {
            Some(join) => {
                // При ошибке создания reaper JoinHandle и Consumer остаются
                // удержанными (ManuallyDrop) до завершения процесса.
                let _ = spawn_reaper(join, self.consumer);
            }
            None => {
                // Без JoinHandle нельзя подтвердить отсутствие активного потока.
                std::mem::forget(self.consumer);
            }
        }
    }
}

type HookThreadResult = Result<CaptureReport, WinError>;

fn spawn_reaper(
    join: JoinHandle<HookThreadResult>,
    consumer: Consumer,
) -> io::Result<JoinHandle<()>> {
    spawn_reaper_with(join, consumer, spawn_reaper_thread)
}

fn spawn_reaper_thread(task: Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("als-capture-reaper".to_string())
        .spawn(task)
}

fn spawn_reaper_with<C, S>(
    join: JoinHandle<HookThreadResult>,
    resource: C,
    spawn: S,
) -> io::Result<JoinHandle<()>>
where
    C: Send + 'static,
    S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>>,
{
    // ManuallyDrop не даёт уничтожить захваченные ресурсы вместе с замыканием,
    // если создание reaper-потока не удалось. При успехе reaper извлекает их и
    // освобождает resource только после завершения hook-потока.
    let join = ManuallyDrop::new(join);
    let resource = ManuallyDrop::new(resource);
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        let join = ManuallyDrop::into_inner(join);
        let resource = ManuallyDrop::into_inner(resource);
        wait_for_hook_thread_and_release(join, resource);
    });
    spawn(task)
}

fn wait_for_hook_thread_and_release<C>(join: JoinHandle<HookThreadResult>, resource: C) {
    let _ = join.join();
    drop(resource);
}

fn join_hook_thread(join: JoinHandle<HookThreadResult>) -> Result<CaptureReport, WinError> {
    match join.join() {
        Ok(result) => result,
        Err(_) => Err(WinError {
            message: "поток capture hook завершился паникой".to_string(),
        }),
    }
}

fn spawn_worker_reaper(
    join: JoinHandle<HookThreadResult>,
    worker: CaptureWorker,
) -> io::Result<JoinHandle<()>> {
    spawn_worker_reaper_with(join, worker, spawn_reaper_thread)
}

fn spawn_worker_reaper_with<S>(
    join: JoinHandle<HookThreadResult>,
    worker: CaptureWorker,
    spawn: S,
) -> io::Result<JoinHandle<()>>
where
    S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>>,
{
    // Как у reaper-а capture-сессии: ManuallyDrop сохраняет hook JoinHandle и
    // worker (вместе с Consumer в worker-потоке/результате) при ошибке создания
    // reaper-потока, чтобы ничего не освободить при потенциально активном hook.
    let join = ManuallyDrop::new(join);
    let worker = ManuallyDrop::new(worker);
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        let join = ManuallyDrop::into_inner(join);
        let worker = ManuallyDrop::into_inner(worker);
        finish_worker_reaper(join, worker);
    });
    spawn(task)
}

fn finish_worker_reaper(join: JoinHandle<HookThreadResult>, worker: CaptureWorker) {
    // Строгий порядок: join hook-потока (подтверждённое снятие hook), затем
    // stop worker (флаг и unpark), join worker и только потом освобождение
    // Consumer и остальных ресурсов.
    let _ = join.join();
    worker.stop();
    let _ = worker.join();
}

enum ReadyMessage {
    Started(Consumer),
    Failed(String),
}

/// Контекст callback-а, доступный только в TLS installing hook thread.
struct HookContext {
    core: CaptureCore,
}

/// Защёлка сбоя callback-а на текущую сессию.
///
/// Выставляется, если callback не смог получить доступ к TLS, не нашёл
/// контекст или не смог взять его borrow. Сбрасывается после захвата общего
/// шлюза для новой сессии и фиксируется как внутренняя потеря после
/// подтверждённого снятия hook до построения отчёта.
static CALLBACK_FAULT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CAPTURE_CONTEXT: RefCell<Option<HookContext>> = const { RefCell::new(None) };
}

fn install_hook_context(context: HookContext) -> bool {
    CAPTURE_CONTEXT.with(|cell| match cell.try_borrow_mut() {
        Ok(mut slot) if slot.is_none() => {
            *slot = Some(context);
            true
        }
        _ => {
            drop(context);
            false
        }
    })
}

fn take_hook_context() -> Option<HookContext> {
    CAPTURE_CONTEXT.with(|cell| {
        let mut slot = cell.try_borrow_mut().ok()?;
        slot.take()
    })
}

/// Запускает capture-сессию с ограниченной очередью ёмкости `capacity`.
///
/// Сессия возвращается только после успешной установки hook на отдельном
/// потоке. При ошибке создания потока, очереди или установки hook ресурсы
/// освобождаются, а шлюз возвращается в `Idle` только если hook точно не был
/// установлен. При конфликте с уже активной hook-сессией возвращается ошибка.
pub fn start_capture(capacity: usize) -> Result<CaptureSession, WinError> {
    start_capture_with(capacity, spawn_capture_thread)
}

fn start_capture_with<F>(capacity: usize, spawn: F) -> Result<CaptureSession, WinError>
where
    F: FnOnce(
        usize,
        Arc<AtomicBool>,
        Sender<ReadyMessage>,
    ) -> io::Result<JoinHandle<HookThreadResult>>,
{
    let (ready_tx, ready_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let join = spawn(capacity, Arc::clone(&stop), ready_tx).map_err(|error| WinError {
        message: format!("создание потока capture hook: {error}"),
    })?;

    match ready_rx.recv() {
        Ok(ReadyMessage::Started(consumer)) => Ok(CaptureSession {
            inner: Some(CaptureSessionInner {
                consumer,
                stop,
                join: Some(join),
            }),
        }),
        Ok(ReadyMessage::Failed(message)) => {
            let _ = join.join();
            Err(WinError { message })
        }
        Err(_) => match join.join() {
            Ok(Ok(_)) => Err(WinError {
                message: "поток capture hook завершился до установки hook".to_string(),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(WinError {
                message: "поток capture hook паниковал до установки hook".to_string(),
            }),
        },
    }
}

/// Запускает capture-сессию с ограниченной очередью и worker-потоком.
///
/// [`Consumer`] создаётся на hook-потоке вместе с [`Producer`] и передаётся
/// worker-потоку ровно один раз. Возвращаемая [`WorkerSession`] владеет обоими
/// потоками; callback hook по-прежнему не имеет доступа к `Consumer` и worker.
/// При ошибке запуска worker уже запущенный hook-поток штатно останавливается
/// до освобождения очереди.
pub fn start_capture_with_worker<S>(capacity: usize, sink: S) -> Result<WorkerSession, WinError>
where
    S: FnMut(WorkerOutput) + Send + 'static,
{
    start_capture_with_worker_with(
        capacity,
        sink,
        spawn_capture_thread,
        CaptureWorker::start_checked,
    )
}

fn start_capture_with_worker_with<S, H, W>(
    capacity: usize,
    sink: S,
    spawn_hook: H,
    start_worker: W,
) -> Result<WorkerSession, WinError>
where
    S: FnMut(WorkerOutput) + Send + 'static,
    H: FnOnce(
        usize,
        Arc<AtomicBool>,
        Sender<ReadyMessage>,
    ) -> io::Result<JoinHandle<HookThreadResult>>,
    W: FnOnce(Consumer, S) -> Result<CaptureWorker, (io::Error, Consumer, S)>,
{
    let session = start_capture_with(capacity, spawn_hook)?;
    let parts = session.into_parts();
    let worker = match start_worker(parts.consumer, sink) {
        Ok(worker) => worker,
        Err((error, consumer, sink)) => {
            // Worker не запущен: сначала останавливаем и присоединяем
            // hook-поток с подтверждённым снятием hook, и только затем
            // освобождаем Consumer и sink.
            parts.stop.store(true, Ordering::Release);
            let hook_result = join_hook_thread(parts.join);
            drop(consumer);
            drop(sink);
            let mut message = format!("создание потока capture worker: {error}");
            if let Err(hook_error) = hook_result {
                message.push_str(&format!("; остановка capture hook: {hook_error}"));
            }
            return Err(WinError { message });
        }
    };
    Ok(WorkerSession {
        inner: Some(WorkerSessionInner {
            stop: parts.stop,
            join: parts.join,
            worker,
        }),
    })
}

fn spawn_capture_thread(
    capacity: usize,
    stop: Arc<AtomicBool>,
    ready_tx: Sender<ReadyMessage>,
) -> io::Result<JoinHandle<HookThreadResult>> {
    thread::Builder::new()
        .name("als-capture-hook".to_string())
        .spawn(move || capture_hook_thread(capacity, stop, ready_tx))
}

fn capture_hook_thread(
    capacity: usize,
    stop: Arc<AtomicBool>,
    ready_tx: Sender<ReadyMessage>,
) -> HookThreadResult {
    capture_hook_thread_with(capacity, stop, ready_tx, HookGuard::install)
}

fn capture_hook_thread_with<I>(
    capacity: usize,
    stop: Arc<AtomicBool>,
    ready_tx: Sender<ReadyMessage>,
    install: I,
) -> HookThreadResult
where
    I: FnOnce(HookSession<'static>) -> Result<HookGuard<'static>, WinError>,
{
    let session = match HOOK_SESSION_GATE.try_acquire() {
        Ok(session) => session,
        Err(error) => return fail_before_ready(ready_tx, session_error(error)),
    };

    // Шлюз захвачен: предыдущая hook-сессия завершена, поэтому старую защёлку
    // сбоя callback-а можно безопасно сбросить до установки контекста и hook.
    CALLBACK_FAULT.store(false, Ordering::Release);

    // Очередь и Producer создаются на hook-потоке.
    let (core, consumer) = match CaptureCore::with_capacity(capacity) {
        Ok(pair) => pair,
        Err(error) => {
            session.cancel_before_hook_installed();
            return fail_before_ready(ready_tx, queue_error(error));
        }
    };

    if let Err(error) = ensure_message_queue() {
        drop(core);
        drop(consumer);
        session.cancel_before_hook_installed();
        return fail_before_ready(ready_tx, error);
    }

    if !install_hook_context(HookContext { core }) {
        drop(consumer);
        session.cancel_before_hook_installed();
        return fail_before_ready(
            ready_tx,
            WinError {
                message: "TLS-контекст capture hook уже занят".to_string(),
            },
        );
    }

    let mut hook = match install(session) {
        Ok(hook) => hook,
        Err(error) => {
            drop(take_hook_context());
            drop(consumer);
            return fail_before_ready(ready_tx, error);
        }
    };

    // Вся деятельность после установки hook (включая штатное завершение и
    // повторные попытки снять hook) находится под panic-защитой, чтобы
    // контекст не был освобождён при потенциально активном hook.
    let mut unsent_consumer = None;
    let run = catch_unwind(AssertUnwindSafe(|| -> HookThreadResult {
        match ready_tx.send(ReadyMessage::Started(consumer)) {
            Ok(()) => match run_message_loop(&stop) {
                Ok(()) => finish_hook_lifecycle(&mut hook, None, false),
                Err(error) => finish_hook_lifecycle(&mut hook, Some(error), false),
            },
            Err(error) => {
                // Если получатель исчез, Consumer удерживается до подтверждённого
                // снятия hook вместе с контекстом и очередью.
                match error.0 {
                    ReadyMessage::Started(consumer) => unsent_consumer = Some(consumer),
                    ReadyMessage::Failed(_) => {}
                }
                finish_hook_lifecycle(
                    &mut hook,
                    Some(WinError {
                        message: "получатель capture-сессии недоступен до сигнала готовности"
                            .to_string(),
                    }),
                    true,
                )
            }
        }
    }));

    match run {
        Ok(result) => {
            drop(unsent_consumer);
            result
        }
        Err(payload) => {
            cleanup_after_panic(&mut hook);
            drop(unsent_consumer);
            resume_unwind(payload)
        }
    }
}

fn fail_before_ready(ready_tx: Sender<ReadyMessage>, error: WinError) -> HookThreadResult {
    let message = error.to_string();
    let _ = ready_tx.send(ReadyMessage::Failed(message));
    Err(error)
}

fn session_error(error: HookSessionError) -> WinError {
    let message = match error {
        HookSessionError::AlreadyRunning => "hook-сессия уже выполняется в этом процессе",
        HookSessionError::Poisoned => {
            "снятие предыдущего hook завершилось ошибкой; новые hook-сессии запрещены до завершения процесса"
        }
    };
    WinError {
        message: message.to_string(),
    }
}

fn queue_error(error: QueueError) -> WinError {
    WinError {
        message: format!("очередь capture: {error}"),
    }
}

fn api_error(what: &str, error: windows::core::Error) -> WinError {
    WinError {
        message: format!("{what}: {error}"),
    }
}

/// Создаёт очередь сообщений потока до установки hook и сигнала готовности.
fn ensure_message_queue() -> Result<(), WinError> {
    let mut msg = MSG::default();
    unsafe { SetLastError(ERROR_SUCCESS) };
    let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    if has_message.0 != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(0) {
        return Ok(());
    }
    Err(WinError {
        message: format!("PeekMessageW (создание очереди сообщений): {error}"),
    })
}

/// Основной message loop hook-потока.
///
/// Флаг остановки проверяется до и после неблокирующего опроса, а ожидание
/// ограничено `STOP_WAIT_MS`, поэтому поток не может ждать остановки вечно.
/// `WM_QUIT` извлекается из очереди и завершает цикл без `DispatchMessageW`.
fn run_message_loop(stop: &AtomicBool) -> Result<(), WinError> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if pump_available_messages()? {
            return Ok(());
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let wait = unsafe { MsgWaitForMultipleObjects(None, false, STOP_WAIT_MS, QS_ALLINPUT) };
        if wait.0 == WAIT_OBJECT_0.0 || wait.0 == WAIT_TIMEOUT.0 {
            continue;
        }
        return Err(last_os_error("MsgWaitForMultipleObjects"));
    }
}

/// Неблокирующе обрабатывает доступные сообщения потока.
///
/// Возвращает `true`, если из очереди был извлечён `WM_QUIT`; само сообщение
/// не диспетчеризуется. Ошибка `PeekMessageW` при `FALSE` определяется по
/// ненулевому коду последней ошибки.
fn pump_available_messages() -> Result<bool, WinError> {
    let mut msg = MSG::default();
    for _ in 0..MAX_MESSAGES_PER_POLL {
        unsafe { SetLastError(ERROR_SUCCESS) };
        let has_message = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
        if has_message.0 == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                return Err(WinError {
                    message: format!("PeekMessageW: {error}"),
                });
            }
            return Ok(false);
        }
        if msg.message == WM_QUIT {
            return Ok(true);
        }
        unsafe { DispatchMessageW(&msg) };
    }
    Ok(false)
}

/// Снимает hook и только после подтверждения освобождает контекст.
///
/// Паника в попытке снятия или в паузе перехватывается и не разматывает поток,
/// пока hook не снят подтверждённо. Возвращает результат `release_context` и
/// первую ошибку/панику снятия (если она была). Функция не возвращается, пока
/// снятие hook не подтверждено, поэтому ресурсы не могут быть освобождены при
/// потенциально активном hook.
fn complete_stop_with<C, U, W, R>(
    mut try_unhook: U,
    mut wait_before_retry: W,
    mut release_context: R,
) -> (Option<C>, Option<WinError>)
where
    U: FnMut() -> Result<(), WinError>,
    W: FnMut(),
    R: FnMut() -> Option<C>,
{
    let mut first_error = None;
    loop {
        match catch_unwind(AssertUnwindSafe(&mut try_unhook)) {
            Ok(Ok(())) => return (release_context(), first_error),
            Ok(Err(error)) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            Err(_) => {
                // Паника при попытке снятия не подтверждает unhook: hook может
                // оставаться активным, поэтому повторяем попытку.
                if first_error.is_none() {
                    first_error = Some(WinError {
                        message: "паника при снятии hook; снятие не подтверждено".to_string(),
                    });
                }
            }
        }
        if catch_unwind(AssertUnwindSafe(&mut wait_before_retry)).is_err() {
            // Повторная паника в pump/retry также не должна разматывать
            // installing thread, пока hook не снят. Пауза сохраняет ограничение
            // частоты повторных попыток.
            thread::sleep(Duration::from_millis(UNHOOK_RETRY_INTERVAL_MS));
        }
    }
}

fn wait_before_unhook_retry() {
    // Пока hook потенциально активен, продолжаем неблокирующе обрабатывать
    // сообщения потока; WM_QUIT поглощается и не завершает поток. Паника в pump
    // перехватывается и не прерывает recovery.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _ = pump_available_messages();
    }));
    thread::sleep(Duration::from_millis(UNHOOK_RETRY_INTERVAL_MS));
}

fn finish_hook_lifecycle(
    hook: &mut HookGuard<'_>,
    run_error: Option<WinError>,
    force_poison: bool,
) -> HookThreadResult {
    let (mut context, unhook_error) = complete_stop_with(
        || hook.unhook(),
        wait_before_unhook_retry,
        take_hook_context,
    );

    // Снятие hook подтверждено. Сбой callback-а фиксируется как внутренняя
    // потеря до снятия статистики и освобождения контекста с Producer-ом.
    if CALLBACK_FAULT.load(Ordering::Acquire) {
        if let Some(context) = context.as_mut() {
            context.core.mark_internal_loss();
        }
    }

    // Только теперь можно читать статистику и освобождать контекст с
    // Producer-ом.
    let report = context.as_ref().map(|context| CaptureReport {
        stats: *context.core.stats(),
        terminal: context.core.is_terminal(),
    });
    drop(context);

    let poisoned = force_poison || unhook_error.is_some() || report.is_none();
    let mut failures = Vec::new();
    if let Some(error) = run_error {
        failures.push(error.to_string());
    }
    if let Some(error) = unhook_error {
        failures.push(error.to_string());
    }
    if report.is_none() {
        failures.push("TLS-контекст capture hook отсутствует при завершении".to_string());
    }

    let mut message = String::new();
    for failure in &failures {
        if !message.is_empty() {
            message.push_str("; ");
        }
        message.push_str(failure);
    }

    let result = if failures.is_empty() {
        Ok(report.expect("отчёт проверен выше"))
    } else {
        Err(WinError { message })
    };

    // Переход шлюза выполняется последним: после него функция не делает
    // операций, способных паниковать, и не оставляет незавершённый lifecycle.
    if poisoned {
        hook.poison_session();
    } else {
        hook.finish_session();
    }

    result
}

fn cleanup_after_panic(hook: &mut HookGuard<'_>) {
    let (_context, _error) = complete_stop_with(
        || hook.unhook(),
        wait_before_unhook_retry,
        take_hook_context,
    );
    // После паники штатное завершение в Idle запрещено, даже если hook уже
    // снят: шлюз фиксируется как Poisoned.
    hook.poison_session();
}

/// Callback низкоуровневого клавиатурного hook.
///
/// Для `HC_ACTION` проверяет TLS-контекст и обрабатывает событие; доступ к
/// контексту освобождается до вызова `CallNextHookEx`. Каждое событие
/// безусловно передаётся дальше ровно одним вызовом `CallNextHookEx`.
unsafe extern "system" fn capture_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION {
        process_action(wparam.0 as u64, lparam.0);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Обрабатывает `HC_ACTION` в TLS hook-потока и выставляет `CALLBACK_FAULT`
/// при сбое доступа к TLS.
fn process_action(w_param: u64, l_param: isize) {
    process_action_with(|| {
        CAPTURE_CONTEXT.try_with(|cell| process_action_in(cell, w_param, l_param))
    });
}

/// Фиксирует ошибку доступа к TLS как сбой callback-а.
fn process_action_with<F, E>(access: F)
where
    F: FnOnce() -> Result<(), E>,
{
    if access().is_err() {
        CALLBACK_FAULT.store(true, Ordering::Release);
    }
}

/// Обрабатывает действие в уже доступном TLS-слоте или фиксирует сбой borrow
/// либо отсутствие контекста.
fn process_action_in(cell: &RefCell<Option<HookContext>>, w_param: u64, l_param: isize) {
    let Ok(mut slot) = cell.try_borrow_mut() else {
        CALLBACK_FAULT.store(true, Ordering::Release);
        return;
    };
    let Some(context) = slot.as_mut() else {
        CALLBACK_FAULT.store(true, Ordering::Release);
        return;
    };
    handle_event(context, w_param, l_param);
}

/// Проверяет указатель `lParam` и передаёт поля события в [`CaptureCore`].
///
/// Некорректный (нулевой или невыровненный) указатель не разыменовывается:
/// очередь сразу переводится в терминальное состояние внутренней потерей.
/// Из `KBDLLHOOKSTRUCT` читаются только `vkCode`, `scanCode` и `flags`;
/// `time` и `dwExtraInfo` не читаются.
fn handle_event(context: &mut HookContext, w_param: u64, l_param: isize) {
    let address = l_param as usize;
    if address == 0 || address % align_of::<KBDLLHOOKSTRUCT>() != 0 {
        context.core.mark_internal_loss();
        return;
    }
    let ptr = address as *const KBDLLHOOKSTRUCT;
    // SAFETY: указатель ненулевой и выровнен для KBDLLHOOKSTRUCT; по контракту
    // WH_KEYBOARD_LL для HC_ACTION lParam указывает на действительный
    // KBDLLHOOKSTRUCT. Читаются только три разрешённых поля.
    let (vk_code, scan_code, flags) = unsafe {
        (
            std::ptr::addr_of!((*ptr).vkCode).read(),
            std::ptr::addr_of!((*ptr).scanCode).read(),
            std::ptr::addr_of!((*ptr).flags).read().0,
        )
    };
    let _ = context.core.on_event(w_param, vk_code, scan_code, flags);
}

struct HookGuard<'a> {
    hook: Option<HHOOK>,
    session: Option<HookSession<'a>>,
}

impl<'a> HookGuard<'a> {
    fn install(session: HookSession<'a>) -> Result<Self, WinError> {
        Self::install_with(session, || unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(capture_hook_proc), None, 0)
        })
    }

    fn install_with<I>(session: HookSession<'a>, install: I) -> Result<Self, WinError>
    where
        I: FnOnce() -> windows::core::Result<HHOOK>,
    {
        match install() {
            Ok(hook) => Ok(Self {
                hook: Some(hook),
                session: Some(session),
            }),
            Err(error) => {
                session.cancel_before_hook_installed();
                Err(api_error("SetWindowsHookExW (WH_KEYBOARD_LL)", error))
            }
        }
    }

    fn unhook(&mut self) -> Result<(), WinError> {
        self.unhook_with(|hook| unsafe { UnhookWindowsHookEx(hook) })
    }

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
        // Последняя защита: при ошибке `unhook_with` уже переводит сессию в
        // Poisoned и сохраняет HHOOK; при успехе оставшийся armed-токен при
        // уничтожении поля также переведёт шлюз в Poisoned, а не в Idle.
        let _ = self.unhook();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::io;
    use std::mem::align_of;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, Instant};

    use als_core::capture::{CaptureCore, CaptureOutcome, CaptureStats, EventClass};
    use als_core::hook_event::{decode_hook_event, HookDecision, LostReason, WM_KEYDOWN, WM_KEYUP};
    use als_core::queue::Pop;
    use als_core::raw_key::{LLKHF_EXTENDED, LLKHF_UP};
    use als_core::stream::InvalidateReason;
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::UI::WindowsAndMessaging::{HHOOK, KBDLLHOOKSTRUCT, KBDLLHOOKSTRUCT_FLAGS};

    use super::{
        capture_hook_thread_with, cleanup_after_panic, complete_stop_with, finish_hook_lifecycle,
        install_hook_context, process_action_in, process_action_with, spawn_capture_thread,
        spawn_reaper_thread, spawn_reaper_with, spawn_worker_reaper_with, start_capture,
        start_capture_with, start_capture_with_worker, start_capture_with_worker_with,
        take_hook_context, CaptureReport, CaptureSession, CaptureSessionInner, HookContext,
        HookGuard, HookThreadResult, ReadyMessage, WinError, CALLBACK_FAULT, CAPTURE_CONTEXT,
        HOOK_SESSION_GATE,
    };
    use crate::capture_worker::{
        CaptureWorker, WorkerConfig, WorkerHandle, WorkerOutput, WorkerStatus,
    };
    use crate::hook::run_keyboard_hook_diagnostic;
    use crate::hook_session::{HookSessionError, HookSessionGate, HookSessionState};

    static GLOBAL_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_global_hook_tests() -> MutexGuard<'static, ()> {
        GLOBAL_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn reset_callback_fault() {
        CALLBACK_FAULT.store(false, Ordering::Release);
    }

    fn hook_data(vk_code: u32, scan_code: u32, flags: u32) -> KBDLLHOOKSTRUCT {
        KBDLLHOOKSTRUCT {
            vkCode: vk_code,
            scanCode: scan_code,
            flags: KBDLLHOOKSTRUCT_FLAGS(flags),
            time: 0xDEAD_BEEF,
            dwExtraInfo: usize::MAX,
        }
    }

    fn lparam_of(data: &KBDLLHOOKSTRUCT) -> isize {
        data as *const KBDLLHOOKSTRUCT as isize
    }

    fn take_context(cell: &RefCell<Option<HookContext>>) -> HookContext {
        cell.borrow_mut()
            .take()
            .expect("TLS-контекст должен присутствовать")
    }

    fn assert_stats_consistent(stats: &CaptureStats) {
        assert_eq!(
            stats.received(),
            stats.published() + stats.lost() + stats.overflowed() + stats.after_terminal()
        );
        let by_class: u64 = EventClass::ALL
            .iter()
            .map(|&class| stats.published_by_class(class))
            .sum();
        assert_eq!(by_class, stats.published());
        let by_reason: u64 = LostReason::ALL
            .iter()
            .map(|&reason| stats.lost_by_reason(reason))
            .sum();
        assert_eq!(by_reason, stats.lost());
        assert!(stats.internal_losses() <= 1);
    }

    fn wait_for_gate_state(expected: HookSessionState) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if HOOK_SESSION_GATE.state() == expected {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(HOOK_SESSION_GATE.state(), expected);
    }

    fn fake_hook() -> HHOOK {
        HHOOK(0x1234usize as *mut c_void)
    }

    fn fake_win32_error() -> windows::core::Error {
        windows::core::Error::new(E_FAIL, "mock Win32 failure")
    }

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct SendOnDrop(mpsc::Sender<()>);

    impl Drop for SendOnDrop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    fn wait_until<F>(predicate: F, what: &str)
    where
        F: Fn() -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::yield_now();
        }
    }

    #[test]
    fn set_windows_hook_ex_error_cancels_gate_to_idle() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");

        let error = HookGuard::install_with(session, || Err(fake_win32_error()))
            .err()
            .expect("ошибка установки hook");

        assert!(error.to_string().contains("SetWindowsHookExW"));
        assert_eq!(gate.state(), HookSessionState::Idle);
        assert!(gate.try_acquire().is_ok());
    }

    #[test]
    fn successful_unhook_finishes_only_after_explicit_snapshot_step() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard =
            HookGuard::install_with(session, || Ok(fake_hook())).expect("установка hook");

        assert_eq!(gate.state(), HookSessionState::Running);
        assert!(guard.hook.is_some());

        guard.unhook_with(|_| Ok(())).expect("успешное снятие");
        assert!(guard.hook.is_none());
        assert_eq!(gate.state(), HookSessionState::Running);

        guard.finish_session();
        assert_eq!(gate.state(), HookSessionState::Idle);
    }

    #[test]
    fn unhook_error_poisons_gate_and_retains_handle_until_retry() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard =
            HookGuard::install_with(session, || Ok(fake_hook())).expect("установка hook");

        let error = guard
            .unhook_with(|_| Err(fake_win32_error()))
            .expect_err("ошибка снятия");
        assert!(error.to_string().contains("UnhookWindowsHookEx"));
        assert!(guard.hook.is_some());
        assert!(guard.session.is_none());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));

        guard.unhook_with(|_| Ok(())).expect("повторное снятие");
        assert!(guard.hook.is_none());
        guard.finish_session();
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn dropping_confirmed_unhook_without_finish_poisons_gate() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard =
            HookGuard::install_with(session, || Ok(fake_hook())).expect("установка hook");
        guard.unhook_with(|_| Ok(())).expect("успешное снятие");
        assert_eq!(gate.state(), HookSessionState::Running);

        drop(guard);

        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn panic_cleanup_poisons_gate_even_when_unhook_is_not_needed() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard = HookGuard {
            hook: None,
            session: Some(session),
        };

        cleanup_after_panic(&mut guard);

        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn failed_unhook_retains_callback_context_and_poisons_gate_until_retry() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard =
            HookGuard::install_with(session, || Ok(fake_hook())).expect("установка hook");
        assert_eq!(gate.state(), HookSessionState::Running);

        let (core, consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        assert!(install_hook_context(HookContext { core }));
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_some()));

        let attempts = Cell::new(0usize);
        let hook_retained_after_failure = Cell::new(false);
        let context_present_waiting_retry = Cell::new(false);
        let (context, first_error) = complete_stop_with(
            || {
                assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_some()));
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt == 1 {
                    let result = guard.unhook_with(|_| Err(fake_win32_error()));
                    hook_retained_after_failure.set(guard.hook.is_some());
                    result
                } else {
                    guard.unhook_with(|_| Ok(()))
                }
            },
            || {
                assert_eq!(gate.state(), HookSessionState::Poisoned);
                context_present_waiting_retry
                    .set(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_some()));
            },
            take_hook_context,
        );

        assert_eq!(attempts.get(), 2);
        assert!(first_error.is_some());
        assert!(hook_retained_after_failure.get());
        assert!(context_present_waiting_retry.get());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(guard.hook.is_none());
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));
        assert!(context.is_some());
        drop(context);
        drop(consumer);

        guard.poison_session();
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn drop_returns_control_during_simulated_persistent_unhook_failure() {
        let (core, consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        let stop = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let thread_stop = Arc::clone(&stop);
        let join = thread::spawn(move || -> HookThreadResult {
            while !thread_stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            // Имитация постоянной ошибки UnhookWindowsHookEx: hook-поток
            // удерживает контекст и не завершается до принудительного release.
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            drop(core);
            Err(WinError {
                message: "постоянная ошибка unhook".to_string(),
            })
        });
        let session = CaptureSession {
            inner: Some(CaptureSessionInner {
                consumer,
                stop: Arc::clone(&stop),
                join: Some(join),
            }),
        };

        let started = Instant::now();
        drop(session);
        let elapsed = started.elapsed();

        assert!(stop.load(Ordering::Acquire));
        assert!(
            elapsed < Duration::from_millis(500),
            "Drop заблокировался на {elapsed:?} при незавершённом hook-потоке"
        );
        let _ = release_tx.send(());
    }

    #[test]
    fn reaper_releases_resource_only_after_hook_thread_finishes() {
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let join = thread::spawn(move || -> HookThreadResult {
            let _ = finish_rx.recv();
            Err(WinError {
                message: "тестовый hook-поток".to_string(),
            })
        });
        let dropped = Arc::new(AtomicBool::new(false));
        let reaper = spawn_reaper_with(join, DropProbe(Arc::clone(&dropped)), spawn_reaper_thread)
            .expect("создание reaper-потока");

        assert!(!dropped.load(Ordering::Acquire));
        thread::sleep(Duration::from_millis(20));
        assert!(!dropped.load(Ordering::Acquire));

        let _ = finish_tx.send(());
        reaper.join().expect("завершение reaper-потока");
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn reaper_creation_failure_retains_resource_without_premature_drop() {
        let dropped = Arc::new(AtomicBool::new(false));
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let (finished_tx, finished_rx) = mpsc::channel::<()>();
        let join = thread::spawn(move || -> HookThreadResult {
            let _ = finish_rx.recv();
            let _ = finished_tx.send(());
            Err(WinError {
                message: "тестовый hook-поток".to_string(),
            })
        });

        let result = spawn_reaper_with(join, DropProbe(Arc::clone(&dropped)), |task| {
            drop(task);
            Err(io::Error::other("mock reaper spawn failure"))
        });

        assert!(result.is_err());
        assert!(!dropped.load(Ordering::Acquire));
        let _ = finish_tx.send(());
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток должен завершиться");
        assert!(!dropped.load(Ordering::Acquire));
    }

    #[test]
    fn panic_in_recovery_pump_keeps_context_until_confirmed_unhook() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("тестовая сессия");
        let mut guard =
            HookGuard::install_with(session, || Ok(fake_hook())).expect("установка hook");

        let (core, consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        assert!(install_hook_context(HookContext { core }));

        let attempts = Cell::new(0usize);
        let wait_calls = Cell::new(0usize);
        let context_present_when_wait_panicked = Cell::new(false);
        let (context, first_error) = complete_stop_with(
            || {
                assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_some()));
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                if attempt == 1 {
                    guard.unhook_with(|_| Err(fake_win32_error()))
                } else {
                    guard.unhook_with(|_| Ok(()))
                }
            },
            || {
                wait_calls.set(wait_calls.get() + 1);
                context_present_when_wait_panicked
                    .set(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_some()));
                if wait_calls.get() == 1 {
                    panic!("mock panic in recovery pump");
                }
            },
            take_hook_context,
        );

        assert_eq!(attempts.get(), 2);
        assert_eq!(wait_calls.get(), 1);
        assert!(first_error.is_some());
        assert!(context_present_when_wait_panicked.get());
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(guard.hook.is_none());
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));
        assert!(context.is_some());
        drop(context);
        drop(consumer);

        guard.poison_session();
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn hook_install_failure_clears_tls_context_and_returns_gate_to_idle() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));

        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let result = capture_hook_thread_with(8, stop, ready_tx, |session| {
            HookGuard::install_with(session, || Err(fake_win32_error()))
        });

        assert!(result.is_err());
        match ready_rx.try_recv() {
            Ok(ReadyMessage::Failed(message)) => {
                assert!(message.contains("SetWindowsHookExW"));
            }
            _ => panic!("ожидалось сообщение об ошибке установки hook"),
        }
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn thread_creation_failure_leaves_gate_unchanged() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let error = start_capture_with(8, |_, _, _| Err(io::Error::other("mock spawn failure")))
            .err()
            .expect("ошибка создания потока");
        assert!(error.to_string().contains("создание потока"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let held = HOOK_SESSION_GATE
            .try_acquire()
            .expect("шлюз для проверки отсутствия ложного освобождения");
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let error = start_capture_with(8, |_, _, _| Err(io::Error::other("mock spawn failure")))
            .err()
            .expect("ошибка создания потока");
        assert!(error.to_string().contains("создание потока"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        held.cancel_before_hook_installed();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn invalid_capacity_leaves_gate_idle_and_reports_queue_error() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let error = start_capture(3).err().expect("ошибка ёмкости очереди");

        assert!(error.to_string().contains("очередь capture"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn start_capture_rejects_when_other_hook_session_holds_gate() {
        let _lock = lock_global_hook_tests();
        let held = HOOK_SESSION_GATE
            .try_acquire()
            .expect("шлюз должен быть свободен для теста");
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let error = start_capture(8)
            .err()
            .expect("вторая hook-сессия должна быть отклонена");
        assert!(error.to_string().contains("уже выполняется"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        held.cancel_before_hook_installed();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn real_windows_lifecycle_start_stop_restart_and_drop() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let mut session = start_capture(8).expect("реальная установка WH_KEYBOARD_LL");
        assert_eq!(session.consumer_mut().capacity(), 8);
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let error = start_capture(4)
            .err()
            .expect("повторный start при активной сессии должен быть отклонён");
        assert!(error.to_string().contains("уже выполняется"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let diagnostic_error = run_keyboard_hook_diagnostic(Duration::from_millis(1))
            .expect_err("диагностический hook должен быть отклонён активной capture-сессией");
        assert!(diagnostic_error.to_string().contains("уже выполняется"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let report = session.stop().expect("штатная остановка capture-сессии");
        assert_stats_consistent(report.stats());
        assert_eq!(
            report.is_terminal(),
            report.stats().lost() > 0
                || report.stats().overflowed() > 0
                || report.stats().internal_losses() > 0
        );
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let session_after_stop = start_capture(4).expect("start после успешного stop");
        drop(session_after_stop);
        wait_for_gate_state(HookSessionState::Idle);

        let session_after_drop = start_capture(1).expect("start после Drop");
        let report = session_after_drop
            .stop()
            .expect("остановка после повторного старта");
        assert_stats_consistent(report.stats());
        assert_eq!(
            report.is_terminal(),
            report.stats().lost() > 0
                || report.stats().overflowed() > 0
                || report.stats().internal_losses() > 0
        );
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn callback_decodes_valid_hook_event() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();

        let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        let cell = RefCell::new(Some(HookContext { core }));
        let data = hook_data(0x41, 0x1E, LLKHF_EXTENDED);
        process_action_in(&cell, WM_KEYDOWN, lparam_of(&data));

        assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
        let context = take_context(&cell);
        let stats = *context.core.stats();
        assert_eq!(stats.received(), 1);
        assert_eq!(stats.published(), 1);
        assert_eq!(stats.lost(), 0);
        assert_eq!(stats.overflowed(), 0);
        assert_eq!(stats.after_terminal(), 0);
        assert_eq!(stats.internal_losses(), 0);
        assert_eq!(stats.published_by_class(EventClass::Other), 1);
        assert!(!context.core.is_terminal());
        assert_stats_consistent(&stats);
        drop(context);

        let expected = match decode_hook_event(WM_KEYDOWN, 0x41, 0x1E, LLKHF_EXTENDED) {
            HookDecision::Event(event) => event,
            HookDecision::Lost(_) => panic!("тестовое событие должно декодироваться"),
        };
        assert_eq!(consumer.pop(), Pop::Event(expected));
        assert_eq!(consumer.pop(), Pop::Empty);
    }

    #[test]
    fn callback_ignores_time_and_extra_info_fields() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();
        let expected = match decode_hook_event(WM_KEYDOWN, 0x42, 0x30, 0) {
            HookDecision::Event(event) => event,
            HookDecision::Lost(_) => panic!("тестовое событие должно декодироваться"),
        };

        for (time, extra_info) in [
            (0u32, 0usize),
            (u32::MAX, usize::MAX),
            (0x0123_4567, 0x89AB_CDEFusize),
        ] {
            let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
            let cell = RefCell::new(Some(HookContext { core }));
            let data = KBDLLHOOKSTRUCT {
                vkCode: 0x42,
                scanCode: 0x30,
                flags: KBDLLHOOKSTRUCT_FLAGS(0),
                time,
                dwExtraInfo: extra_info,
            };
            process_action_in(&cell, WM_KEYDOWN, lparam_of(&data));

            assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
            let context = take_context(&cell);
            let stats = *context.core.stats();
            assert_eq!(stats.received(), 1);
            assert_eq!(stats.published(), 1);
            assert_eq!(stats.published_by_class(EventClass::Other), 1);
            assert_stats_consistent(&stats);
            drop(context);
            assert_eq!(consumer.pop(), Pop::Event(expected));
            assert_eq!(consumer.pop(), Pop::Empty);
        }
    }

    #[test]
    fn callback_losses_invalid_message_fields_and_direction() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();

        let cases = [
            (
                0x0102u64,
                0x41u32,
                0x1Eu32,
                0u32,
                LostReason::UnknownMessage,
            ),
            (WM_KEYDOWN, 0, 0x1E, 0, LostReason::InvalidVkCode),
            (WM_KEYDOWN, 0x41, 0x100, 0, LostReason::InvalidScanCode),
            (WM_KEYDOWN, 0x41, 0x1E, 0x04, LostReason::InvalidFlags),
            (WM_KEYDOWN, 0x41, 0x1E, 0x02, LostReason::InvalidFlags),
            (
                WM_KEYDOWN,
                0x41,
                0x1E,
                LLKHF_UP,
                LostReason::DirectionMismatch,
            ),
            (WM_KEYUP, 0x41, 0x1E, 0, LostReason::DirectionMismatch),
        ];

        for (w_param, vk_code, scan_code, flags, reason) in cases {
            let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
            let cell = RefCell::new(Some(HookContext { core }));
            let data = hook_data(vk_code, scan_code, flags);
            process_action_in(&cell, w_param, lparam_of(&data));

            assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
            let context = take_context(&cell);
            let stats = *context.core.stats();
            assert_eq!(stats.received(), 1);
            assert_eq!(stats.published(), 0);
            assert_eq!(stats.lost(), 1);
            assert_eq!(stats.lost_by_reason(reason), 1);
            assert_eq!(stats.overflowed(), 0);
            assert_eq!(stats.internal_losses(), 0);
            assert!(context.core.is_terminal());
            assert_stats_consistent(&stats);
            drop(context);
            assert_eq!(consumer.pop(), Pop::Overflowed);
        }
    }

    #[test]
    fn callback_preserves_full_width_wparam() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();
        let data = hook_data(0x41, 0x1E, 0);

        for w_param in [WM_KEYDOWN | (1u64 << 32), u64::MAX] {
            let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
            let cell = RefCell::new(Some(HookContext { core }));
            process_action_in(&cell, w_param, lparam_of(&data));

            assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
            let context = take_context(&cell);
            let stats = *context.core.stats();
            assert_eq!(stats.received(), 1);
            assert_eq!(stats.published(), 0);
            assert_eq!(stats.lost(), 1);
            assert_eq!(stats.lost_by_reason(LostReason::UnknownMessage), 1);
            assert_eq!(stats.internal_losses(), 0);
            assert!(context.core.is_terminal());
            assert_stats_consistent(&stats);
            drop(context);
            assert_eq!(consumer.pop(), Pop::Overflowed);
        }
    }

    #[test]
    fn callback_null_or_misaligned_pointer_marks_internal_loss() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();
        let aligned: u64 = 0;
        let misaligned = (std::ptr::addr_of!(aligned) as usize + 1) as isize;
        assert_ne!(
            misaligned as usize % align_of::<KBDLLHOOKSTRUCT>(),
            0,
            "тестовый указатель должен быть невыровнен"
        );

        for l_param in [0isize, misaligned] {
            let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
            let cell = RefCell::new(Some(HookContext { core }));
            process_action_in(&cell, WM_KEYDOWN, l_param);

            assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
            let context = take_context(&cell);
            let stats = *context.core.stats();
            assert_eq!(stats.received(), 0);
            assert_eq!(stats.published(), 0);
            assert_eq!(stats.lost(), 0);
            assert_eq!(stats.overflowed(), 0);
            assert_eq!(stats.after_terminal(), 0);
            assert_eq!(stats.internal_losses(), 1);
            assert!(context.core.is_terminal());
            assert_stats_consistent(&stats);
            drop(context);
            assert_eq!(consumer.pop(), Pop::Overflowed);
        }
    }

    #[test]
    fn callback_fault_latch_covers_tls_missing_context_and_borrow_failure() {
        let _lock = lock_global_hook_tests();

        reset_callback_fault();
        process_action_with(|| Err::<(), ()>(()));
        assert!(CALLBACK_FAULT.load(Ordering::Acquire));

        reset_callback_fault();
        let empty = RefCell::new(None::<HookContext>);
        process_action_in(&empty, WM_KEYDOWN, 0);
        assert!(CALLBACK_FAULT.load(Ordering::Acquire));

        reset_callback_fault();
        let (core, _consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        let cell = RefCell::new(Some(HookContext { core }));
        let held = cell.borrow();
        process_action_in(&cell, WM_KEYDOWN, 0);
        assert!(CALLBACK_FAULT.load(Ordering::Acquire));
        drop(held);
        let context = take_context(&cell);
        assert_eq!(context.core.stats().received(), 0);
        assert_eq!(context.core.stats().internal_losses(), 0);
        assert!(!context.core.is_terminal());
        reset_callback_fault();
    }

    #[test]
    fn callback_fault_is_finalized_before_report_and_consumer_release() {
        let _lock = lock_global_hook_tests();
        reset_callback_fault();
        let (core, mut consumer) = CaptureCore::with_capacity(8).expect("тестовая очередь");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = mpsc::channel();
        let join = thread::spawn(move || -> HookThreadResult {
            let gate = HookSessionGate::new();
            let session = gate.try_acquire().expect("локальный шлюз теста");
            assert!(install_hook_context(HookContext { core }));
            let mut guard = HookGuard {
                hook: None,
                session: Some(session),
            };
            CALLBACK_FAULT.store(true, Ordering::Release);
            ready_tx.send(()).expect("сигнал готовности теста");
            while !thread_stop.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let report = finish_hook_lifecycle(&mut guard, None, false)?;
            assert_eq!(gate.state(), HookSessionState::Idle);
            assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));
            Ok(report)
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток теста должен быть готов");
        // До подтверждённого снятия hook внутренняя потеря ещё не применена.
        assert_eq!(consumer.pop(), Pop::Empty);

        let inner = CaptureSessionInner {
            consumer,
            stop,
            join: Some(join),
        };
        let report = inner.finish().expect("отчёт после снятия hook");
        assert_eq!(report.stats().received(), 0);
        assert_eq!(report.stats().published(), 0);
        assert_eq!(report.stats().internal_losses(), 1);
        assert!(report.is_terminal());
        assert_stats_consistent(report.stats());
        reset_callback_fault();
    }

    #[test]
    fn new_capture_session_resets_callback_fault_only_after_gate_acquire() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        CALLBACK_FAULT.store(true, Ordering::Release);

        // Пока шлюз занят, отклонённая сессия не сбрасывает защёлку активной.
        let held = HOOK_SESSION_GATE
            .try_acquire()
            .expect("шлюз должен быть свободен для теста");
        let rejected = start_capture(8)
            .err()
            .expect("вторая hook-сессия должна быть отклонена");
        assert!(rejected.to_string().contains("уже выполняется"));
        assert!(CALLBACK_FAULT.load(Ordering::Acquire));
        held.cancel_before_hook_installed();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        // Новая сессия после захвата шлюза сбрасывает защёлку до install hook.
        let (ready_tx, ready_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let result = capture_hook_thread_with(8, stop, ready_tx, |session| {
            assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
            HookGuard::install_with(session, || Err(fake_win32_error()))
        });

        assert!(result.is_err());
        match ready_rx.try_recv() {
            Ok(ReadyMessage::Failed(message)) => {
                assert!(message.contains("SetWindowsHookExW"));
            }
            _ => panic!("ожидалось сообщение об ошибке установки hook"),
        }
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        assert!(!CALLBACK_FAULT.load(Ordering::Acquire));
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));
        reset_callback_fault();
    }

    #[test]
    fn real_worker_session_start_stop_and_restart() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);

        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let sink = move |_output: WorkerOutput| {
            let _ = &probe;
        };
        let session = start_capture_with_worker(8, sink).expect("реальная worker-сессия");
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);
        assert!(!dropped.load(Ordering::Acquire));

        let error = start_capture_with_worker(4, |_output: WorkerOutput| {})
            .err()
            .expect("повторный start worker-сессии должен быть отклонён");
        assert!(error.to_string().contains("уже выполняется"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let report = session.stop().expect("штатная остановка worker-сессии");
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        assert!(dropped.load(Ordering::Acquire));
        let capture = report.capture().expect("отчёт capture-сессии");
        assert_stats_consistent(capture.stats());
        assert_eq!(
            capture.is_terminal(),
            capture.stats().lost() > 0
                || capture.stats().overflowed() > 0
                || capture.stats().internal_losses() > 0
        );
        assert_eq!(report.worker().status(), WorkerStatus::Stopped);

        let session_after = start_capture_with_worker(4, |_output: WorkerOutput| {})
            .expect("start после успешной остановки");
        let report_after = session_after
            .stop()
            .expect("остановка после повторного старта");
        assert_stats_consistent(
            report_after
                .capture()
                .expect("отчёт повторной capture-сессии")
                .stats(),
        );
        assert_eq!(report_after.worker().status(), WorkerStatus::Stopped);
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn start_capture_with_worker_rejects_when_gate_is_held() {
        let _lock = lock_global_hook_tests();
        let held = HOOK_SESSION_GATE
            .try_acquire()
            .expect("шлюз должен быть свободен для теста");
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        let error = start_capture_with_worker(8, |_output: WorkerOutput| {})
            .err()
            .expect("вторая hook-сессия должна быть отклонена");
        assert!(error.to_string().contains("уже выполняется"));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Running);

        held.cancel_before_hook_installed();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn worker_session_transfers_consumer_once_and_consumes_capture_queue_events() {
        let caller = thread::current().id();
        let (hook_tid_tx, hook_tid_rx) = mpsc::channel();
        let (hook_done_tx, hook_done_rx) = mpsc::channel();
        let spawn_hook = move |capacity,
                               stop: Arc<AtomicBool>,
                               ready_tx: mpsc::Sender<ReadyMessage>| {
            Ok(thread::spawn(move || -> HookThreadResult {
                let hook_tid = thread::current().id();
                let (mut core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                let outcome = core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0);
                assert!(matches!(outcome, CaptureOutcome::Published(_)));
                ready_tx
                    .send(ReadyMessage::Started(consumer))
                    .expect("сигнал готовности");
                let _ = hook_tid_tx.send(hook_tid);
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                let report = CaptureReport {
                    stats: *core.stats(),
                    terminal: core.is_terminal(),
                };
                let _ = hook_done_tx.send(());
                Ok(report)
            }))
        };
        let (out_tx, out_rx) = mpsc::channel();
        let sink = move |output: WorkerOutput| {
            let _ = out_tx.send((thread::current().id(), output));
        };
        let starts = Arc::new(AtomicUsize::new(0));
        let starts_worker = Arc::clone(&starts);
        let session = start_capture_with_worker_with(8, sink, spawn_hook, move |consumer, sink| {
            starts_worker.fetch_add(1, Ordering::AcqRel);
            assert_eq!(consumer.capacity(), 8);
            CaptureWorker::start_checked(consumer, sink)
        })
        .expect("worker-сессия с тестовым hook-потоком");
        assert_eq!(starts.load(Ordering::Acquire), 1);

        let hook_tid = hook_tid_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("id hook-потока");
        let (worker_tid, output) = out_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("вывод worker-а");
        assert_ne!(worker_tid, caller);
        assert_ne!(worker_tid, hook_tid);
        assert_eq!(
            output,
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );

        let report = session.stop().expect("остановка worker-сессии");
        hook_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
        let capture = report.capture().expect("отчёт hook-сессии");
        assert_eq!(capture.stats().received(), 1);
        assert_eq!(capture.stats().published(), 1);
        assert_stats_consistent(capture.stats());
        let worker = report.worker();
        assert_eq!(worker.status(), WorkerStatus::Stopped);
        assert_eq!(worker.counters().events(), 1);
        assert_eq!(worker.counters().invalidates(), 1);
        assert_eq!(worker.counters().physical_keys(), 0);
        assert_eq!(worker.counters().terminal_steps(), 0);
        assert_eq!(worker.terminal_cause(), None);
        assert!(out_rx.try_recv().is_err());
    }

    #[test]
    fn worker_session_stop_waits_for_hook_before_stopping_worker() {
        let (hook_stopping_tx, hook_stopping_rx) = mpsc::channel();
        let (hook_release_tx, hook_release_rx) = mpsc::channel();
        let (hook_done_tx, hook_done_rx) = mpsc::channel();
        let (sink_drop_tx, sink_drop_rx) = mpsc::channel();
        let spawn_hook =
            move |capacity, stop: Arc<AtomicBool>, ready_tx: mpsc::Sender<ReadyMessage>| {
                Ok(thread::spawn(move || -> HookThreadResult {
                    let (core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                    ready_tx
                        .send(ReadyMessage::Started(consumer))
                        .expect("сигнал готовности");
                    while !stop.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    let _ = hook_stopping_tx.send(());
                    let _ = hook_release_rx.recv();
                    let report = CaptureReport {
                        stats: *core.stats(),
                        terminal: core.is_terminal(),
                    };
                    let _ = hook_done_tx.send(());
                    Ok(report)
                }))
            };
        let sink_probe = SendOnDrop(sink_drop_tx);
        let handle_slot = Arc::new(Mutex::new(None::<WorkerHandle>));
        let handle_slot_worker = Arc::clone(&handle_slot);
        let sink = move |_output: WorkerOutput| {
            let _ = &sink_probe;
        };
        let session = start_capture_with_worker_with(8, sink, spawn_hook, move |consumer, sink| {
            let worker = CaptureWorker::start_checked(consumer, sink)?;
            *handle_slot_worker.lock().unwrap() = Some(worker.handle());
            Ok(worker)
        })
        .expect("worker-сессия");
        let handle = handle_slot.lock().unwrap().take().expect("handle worker-а");

        let (stop_tx, stop_rx) = mpsc::channel();
        let stopper = thread::spawn(move || {
            let _ = stop_tx.send(session.stop());
        });
        hook_stopping_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток увидел stop");
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!handle.is_stop_requested());
        assert!(stop_rx.try_recv().is_err());

        let _ = hook_release_tx.send(());
        let result = stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop завершился")
            .expect("worker-сессия остановлена");
        stopper.join().expect("поток stop");
        assert!(handle.is_stop_requested());
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        hook_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
        sink_drop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker-поток завершился и освободил sink");
        assert!(result.capture().is_ok());
        assert_eq!(result.worker().status(), WorkerStatus::Stopped);
    }

    #[test]
    fn worker_session_drop_uses_reaper_and_does_not_release_resources_early() {
        let (hook_stopping_tx, hook_stopping_rx) = mpsc::channel();
        let (hook_release_tx, hook_release_rx) = mpsc::channel();
        let (hook_done_tx, hook_done_rx) = mpsc::channel();
        let (sink_drop_tx, sink_drop_rx) = mpsc::channel();
        let spawn_hook =
            move |capacity, stop: Arc<AtomicBool>, ready_tx: mpsc::Sender<ReadyMessage>| {
                Ok(thread::spawn(move || -> HookThreadResult {
                    let (core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                    ready_tx
                        .send(ReadyMessage::Started(consumer))
                        .expect("сигнал готовности");
                    while !stop.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    let _ = hook_stopping_tx.send(());
                    let _ = hook_release_rx.recv();
                    let report = CaptureReport {
                        stats: *core.stats(),
                        terminal: core.is_terminal(),
                    };
                    let _ = hook_done_tx.send(());
                    Ok(report)
                }))
            };
        let sink_probe = SendOnDrop(sink_drop_tx);
        let handle_slot = Arc::new(Mutex::new(None::<WorkerHandle>));
        let handle_slot_worker = Arc::clone(&handle_slot);
        let sink = move |_output: WorkerOutput| {
            let _ = &sink_probe;
        };
        let session = start_capture_with_worker_with(8, sink, spawn_hook, move |consumer, sink| {
            let worker = CaptureWorker::start_checked(consumer, sink)?;
            *handle_slot_worker.lock().unwrap() = Some(worker.handle());
            Ok(worker)
        })
        .expect("worker-сессия");
        let handle = handle_slot.lock().unwrap().take().expect("handle worker-а");

        let (drop_done_tx, drop_done_rx) = mpsc::channel();
        let dropper = thread::spawn(move || {
            drop(session);
            let _ = drop_done_tx.send(());
        });
        hook_stopping_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток увидел stop при Drop");
        drop_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Drop не должен блокироваться на hook-потоке");
        dropper.join().expect("поток Drop");
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!handle.is_stop_requested());
        assert!(sink_drop_rx.try_recv().is_err());

        let _ = hook_release_tx.send(());
        hook_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
        sink_drop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reaper остановил worker после hook-потока");
        wait_until(
            || handle.is_stop_requested() && handle.status().is_stopped(),
            "reaper остановил worker",
        );
        assert_eq!(handle.status(), WorkerStatus::Stopped);
    }

    #[test]
    fn worker_reaper_creation_failure_releases_nothing() {
        let (_core, consumer) = CaptureCore::with_capacity(1).expect("очередь");
        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let config = WorkerConfig::new(1, Duration::from_secs(3600)).expect("настройки worker-а");
        let worker = match CaptureWorker::start_with_config_checked(
            consumer,
            move |_output: WorkerOutput| {
                let _ = &probe;
            },
            config,
        ) {
            Ok(worker) => worker,
            Err(_) => panic!("worker должен запуститься"),
        };
        let handle = worker.handle();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let join = thread::spawn(move || -> HookThreadResult {
            let _ = finish_rx.recv();
            let _ = finished_tx.send(());
            Err(WinError {
                message: "тестовый hook-поток".to_string(),
            })
        });

        let result = spawn_worker_reaper_with(join, worker, |task| {
            drop(task);
            Err(io::Error::other("mock reaper spawn failure"))
        });
        assert!(result.is_err());
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!handle.is_stop_requested());
        assert!(!dropped.load(Ordering::Acquire));

        let _ = finish_tx.send(());
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
        assert!(!handle.is_stop_requested());
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!dropped.load(Ordering::Acquire));
    }

    #[test]
    fn worker_startup_failure_cleans_up_started_hook_session() {
        let _lock = lock_global_hook_tests();
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let sink = move |_output: WorkerOutput| {
            let _ = &probe;
        };
        let result =
            start_capture_with_worker_with(8, sink, spawn_capture_thread, |consumer, sink| {
                Err((
                    io::Error::other("mock worker spawn failure"),
                    consumer,
                    sink,
                ))
            });
        let error = result
            .err()
            .expect("запуск worker-а должен завершиться ошибкой");
        assert!(error.to_string().contains("capture worker"));
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
        assert!(CAPTURE_CONTEXT.with(|cell| cell.borrow().is_none()));

        let session = start_capture_with_worker(4, |_output: WorkerOutput| {})
            .expect("новая сессия после очистки");
        let report = session.stop().expect("остановка новой сессии");
        assert!(report.capture().is_ok());
        assert_eq!(report.worker().status(), WorkerStatus::Stopped);
        assert_eq!(HOOK_SESSION_GATE.state(), HookSessionState::Idle);
    }

    #[test]
    fn worker_startup_failure_waits_for_hook_before_releasing_resources() {
        let (hook_stopping_tx, hook_stopping_rx) = mpsc::channel();
        let (hook_release_tx, hook_release_rx) = mpsc::channel();
        let (hook_done_tx, hook_done_rx) = mpsc::channel();
        let spawn_hook =
            move |capacity, stop: Arc<AtomicBool>, ready_tx: mpsc::Sender<ReadyMessage>| {
                Ok(thread::spawn(move || -> HookThreadResult {
                    let (core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                    ready_tx
                        .send(ReadyMessage::Started(consumer))
                        .expect("сигнал готовности");
                    while !stop.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    let _ = hook_stopping_tx.send(());
                    let _ = hook_release_rx.recv();
                    let report = CaptureReport {
                        stats: *core.stats(),
                        terminal: core.is_terminal(),
                    };
                    let _ = hook_done_tx.send(());
                    Ok(report)
                }))
            };
        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let (result_tx, result_rx) = mpsc::channel();
        let starter = thread::spawn(move || {
            let result = start_capture_with_worker_with(
                8,
                move |_output: WorkerOutput| {
                    let _ = &probe;
                },
                spawn_hook,
                |consumer, sink| {
                    Err((
                        io::Error::other("mock worker spawn failure"),
                        consumer,
                        sink,
                    ))
                },
            );
            let _ = result_tx.send(result.err().map(|error| error.to_string()));
        });

        hook_stopping_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток увидел stop");
        assert!(result_rx.try_recv().is_err());
        assert!(!dropped.load(Ordering::Acquire));

        let _ = hook_release_tx.send(());
        let message = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("ошибка запуска worker-а")
            .expect("ожидалась ошибка");
        assert!(message.contains("capture worker"));
        assert!(dropped.load(Ordering::Acquire));
        assert!(hook_done_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        starter.join().expect("поток запуска");
    }

    #[test]
    fn worker_session_unhook_failure_poisons_gate_and_stops_worker() {
        let gate = Arc::new(HookSessionGate::new());
        let gate_thread = Arc::clone(&gate);
        let spawn_hook = move |capacity,
                               stop: Arc<AtomicBool>,
                               ready_tx: mpsc::Sender<ReadyMessage>| {
            Ok(thread::spawn(move || -> HookThreadResult {
                let gate_ref: &HookSessionGate = &gate_thread;
                let session = gate_ref.try_acquire().expect("локальный шлюз");
                let (mut core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                let outcome = core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0);
                assert!(matches!(outcome, CaptureOutcome::Published(_)));
                assert!(install_hook_context(HookContext { core }));
                let mut guard =
                    HookGuard::install_with(session, || Ok(fake_hook())).expect("тестовый hook");
                ready_tx
                    .send(ReadyMessage::Started(consumer))
                    .expect("сигнал готовности");
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                let attempts = Cell::new(0usize);
                let (context, first_error) = complete_stop_with(
                    || {
                        let attempt = attempts.get() + 1;
                        attempts.set(attempt);
                        if attempt == 1 {
                            guard.unhook_with(|_| Err(fake_win32_error()))
                        } else {
                            guard.unhook_with(|_| Ok(()))
                        }
                    },
                    || {},
                    take_hook_context,
                );
                assert_eq!(attempts.get(), 2);
                let first_error = first_error.expect("первая попытка снятия должна дать ошибку");
                assert!(guard.hook.is_none());
                let report = context.as_ref().map(|context| CaptureReport {
                    stats: *context.core.stats(),
                    terminal: context.core.is_terminal(),
                });
                drop(context);
                guard.poison_session();
                assert_eq!(gate_ref.state(), HookSessionState::Poisoned);
                assert!(report.is_some());
                Err(first_error)
            }))
        };
        let (out_tx, out_rx) = mpsc::channel();
        let sink = move |output: WorkerOutput| {
            let _ = out_tx.send(output);
        };
        let session =
            start_capture_with_worker_with(8, sink, spawn_hook, CaptureWorker::start_checked)
                .expect("worker-сессия");
        assert_eq!(
            out_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("вывод worker-а"),
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );

        let report = session.stop().expect("stop worker-сессии");
        let error = report
            .capture()
            .expect_err("ошибка снятия hook должна сохраниться");
        assert!(error.to_string().contains("UnhookWindowsHookEx"));
        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
        assert_eq!(report.worker().status(), WorkerStatus::Stopped);
    }

    #[test]
    fn worker_panic_does_not_release_hook_resources_early() {
        let gate = Arc::new(HookSessionGate::new());
        let gate_thread = Arc::clone(&gate);
        let stop_slot = Arc::new(Mutex::new(None::<Arc<AtomicBool>>));
        let stop_slot_hook = Arc::clone(&stop_slot);
        let (panic_tx, panic_rx) = mpsc::channel();
        let (hook_finished_tx, hook_finished_rx) = mpsc::channel();
        let spawn_hook = move |capacity,
                               stop: Arc<AtomicBool>,
                               ready_tx: mpsc::Sender<ReadyMessage>| {
            *stop_slot_hook.lock().unwrap() = Some(Arc::clone(&stop));
            Ok(thread::spawn(move || -> HookThreadResult {
                let gate_ref: &HookSessionGate = &gate_thread;
                let session = gate_ref.try_acquire().expect("локальный шлюз");
                let (mut core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                let outcome = core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0);
                assert!(matches!(outcome, CaptureOutcome::Published(_)));
                assert!(install_hook_context(HookContext { core }));
                let mut guard =
                    HookGuard::install_with(session, || Ok(fake_hook())).expect("тестовый hook");
                ready_tx
                    .send(ReadyMessage::Started(consumer))
                    .expect("сигнал готовности");
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                let (context, unhook_error) =
                    complete_stop_with(|| guard.unhook_with(|_| Ok(())), || {}, take_hook_context);
                assert!(unhook_error.is_none());
                let report = context.as_ref().map(|context| CaptureReport {
                    stats: *context.core.stats(),
                    terminal: context.core.is_terminal(),
                });
                drop(context);
                guard.finish_session();
                let _ = hook_finished_tx.send(());
                report.ok_or_else(|| WinError {
                    message: "TLS-контекст capture hook отсутствует".to_string(),
                })
            }))
        };
        let handle_slot = Arc::new(Mutex::new(None::<WorkerHandle>));
        let handle_slot_worker = Arc::clone(&handle_slot);
        let sink = move |_output: WorkerOutput| {
            let _ = panic_tx.send(());
            panic!("mock worker sink panic");
        };
        let session = start_capture_with_worker_with(8, sink, spawn_hook, move |consumer, sink| {
            let worker = CaptureWorker::start_checked(consumer, sink)?;
            *handle_slot_worker.lock().unwrap() = Some(worker.handle());
            Ok(worker)
        })
        .expect("worker-сессия");
        let handle = handle_slot.lock().unwrap().take().expect("handle worker-а");

        panic_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("sink worker-а вызван");
        wait_until(
            || handle.status().is_faulted(),
            "worker перешёл в Faulted после паники",
        );
        let hook_stop = stop_slot.lock().unwrap().clone().expect("stop flag");
        assert!(!hook_stop.load(Ordering::Acquire));
        assert_eq!(gate.state(), HookSessionState::Running);
        assert!(hook_finished_rx.try_recv().is_err());

        let report = session.stop().expect("остановка worker-сессии");
        hook_finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
        assert_eq!(gate.state(), HookSessionState::Idle);
        let capture = report.capture().expect("отчёт hook-сессии");
        assert_eq!(capture.stats().published(), 1);
        assert_stats_consistent(capture.stats());
        assert_eq!(report.worker().status(), WorkerStatus::Faulted);
        assert_eq!(report.worker().counters().events(), 1);
    }

    #[test]
    fn worker_session_repeated_stop_requests_are_safe() {
        let (hook_done_tx, hook_done_rx) = mpsc::channel();
        let spawn_hook =
            move |capacity, stop: Arc<AtomicBool>, ready_tx: mpsc::Sender<ReadyMessage>| {
                Ok(thread::spawn(move || -> HookThreadResult {
                    let (core, consumer) = CaptureCore::with_capacity(capacity).expect("очередь");
                    ready_tx
                        .send(ReadyMessage::Started(consumer))
                        .expect("сигнал готовности");
                    while !stop.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    let report = CaptureReport {
                        stats: *core.stats(),
                        terminal: core.is_terminal(),
                    };
                    let _ = hook_done_tx.send(());
                    Ok(report)
                }))
            };
        let handle_slot = Arc::new(Mutex::new(None::<WorkerHandle>));
        let handle_slot_worker = Arc::clone(&handle_slot);
        let session = start_capture_with_worker_with(
            8,
            |_output: WorkerOutput| {},
            spawn_hook,
            move |consumer, sink| {
                let worker = CaptureWorker::start_checked(consumer, sink)?;
                *handle_slot_worker.lock().unwrap() = Some(worker.handle());
                Ok(worker)
            },
        )
        .expect("worker-сессия");
        let handle = handle_slot.lock().unwrap().take().expect("handle worker-а");

        for _ in 0..3 {
            handle.stop();
        }
        let extra = handle.clone();
        thread::spawn(move || extra.stop())
            .join()
            .expect("поток повторного stop");
        wait_until(
            || handle.status().is_stopped(),
            "worker остановлен повторными запросами",
        );

        let report = session.stop().expect("stop worker-сессии");
        assert!(report.capture().is_ok());
        assert_eq!(report.worker().status(), WorkerStatus::Stopped);
        for _ in 0..3 {
            handle.stop();
        }
        assert!(handle.is_stop_requested());
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        hook_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hook-поток завершился");
    }
}
