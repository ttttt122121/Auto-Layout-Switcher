//! Автономный worker-поток обработки очереди capture (D2.5.3b).
//!
//! Модуль не связан с `capture_session`, hook-lifecycle и Windows API: он
//! получает готовый [`Consumer`] и владеет им и [`StreamProcessor`] внутри
//! отдельного потока. На каждой итерации worker извлекает из очереди не более
//! [`WorkerConfig::poll_budget`] элементов через
//! [`StreamProcessor::poll`](als_core::stream::StreamProcessor::poll), а
//! результаты [`Step`] передаёт в sink как [`WorkerOutput`]. Пустая очередь
//! переводит worker в `park_timeout` вместо активного ожидания.
//!
//! [`CaptureWorker`] владеет потоком и `JoinHandle`, [`WorkerHandle`] позволяет
//! идемпотентно запросить остановку и узнать статус. Остановка выставляет флаг
//! и будит спящий поток через [`std::thread::Thread::unpark`]; `join` (а также
//! `Drop` у [`CaptureWorker`]) дожидается завершения потока, поэтому поток
//! никогда не остаётся отделённым (detached), а [`Consumer`] освобождается не
//! раньше его завершения.
//!
//! Sink вызывается только из worker-потока и никогда не вызывается при
//! удержании общей синхронизации: общее состояние построено на атомиках без
//! блокировок и мьютексов. В sink передаётся только [`WorkerOutput`] (без
//! `RawKeyEvent` и его флагов); `Debug` скрывает содержимое физической
//! клавиши. Модуль не пишет журналов и не выводит ключи, текст или значения
//! событий.
//!
//! Паника в пользовательском sink или в цикле worker перехватывается
//! `catch_unwind`, не покидает поток, переводит статус в
//! [`WorkerStatus::Faulted`] и останавливает дальнейшую обработку. Терминальный
//! [`Step::Terminal`] доставляется sink один раз, после чего worker штатно
//! завершается со статусом [`WorkerStatus::Stopped`].

use std::fmt;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

use als_core::queue::Consumer;
use als_core::stream::{
    InvalidateReason, PhysicalKey, Step, StreamProcessor, TerminalCause, WorkerCounters,
};

/// Бюджет опроса очереди по умолчанию (максимум `pop` за один опрос).
pub const DEFAULT_POLL_BUDGET: usize = 64;

/// Пауза простаивающего worker-потока по умолчанию.
pub const DEFAULT_PARK_TIMEOUT: Duration = Duration::from_millis(10);

const WORKER_THREAD_NAME: &str = "als-capture-worker";

const STATUS_RUNNING: u8 = 0;
const STATUS_STOPPED: u8 = 1;
const STATUS_FAULTED: u8 = 2;

/// Настройки worker-цикла: ограниченный бюджет опроса и пауза при простое.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerConfig {
    poll_budget: usize,
    park_timeout: Duration,
}

impl WorkerConfig {
    /// Создаёт настройки с проверкой ненулевого бюджета и паузы.
    pub fn new(poll_budget: usize, park_timeout: Duration) -> Result<Self, WorkerConfigError> {
        if poll_budget == 0 {
            return Err(WorkerConfigError::ZeroPollBudget);
        }
        if park_timeout.is_zero() {
            return Err(WorkerConfigError::ZeroParkTimeout);
        }
        Ok(Self {
            poll_budget,
            park_timeout,
        })
    }

    /// Максимальное число `pop` за один [`StreamProcessor::poll`].
    pub fn poll_budget(&self) -> usize {
        self.poll_budget
    }

    /// Максимальная пауза при пустой очереди.
    pub fn park_timeout(&self) -> Duration {
        self.park_timeout
    }
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            poll_budget: DEFAULT_POLL_BUDGET,
            park_timeout: DEFAULT_PARK_TIMEOUT,
        }
    }
}

/// Ошибка настроек worker-цикла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerConfigError {
    /// Бюджет опроса равен нулю (означал бы бесконечный цикл без опроса).
    ZeroPollBudget,
    /// Нулевая пауза превратила бы простой в busy-loop.
    ZeroParkTimeout,
}

impl fmt::Display for WorkerConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ZeroPollBudget => "бюджет опроса worker-а должен быть больше нуля",
            Self::ZeroParkTimeout => "пауза worker-а при простое должна быть больше нуля",
        })
    }
}

impl std::error::Error for WorkerConfigError {}

/// Состояние worker-потока.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerStatus {
    /// Поток запущен и ещё не завершился.
    Running,
    /// Поток штатно завершился (по остановке или терминальному шагу).
    Stopped,
    /// Поток остановлен из-за паники; дальнейшая обработка запрещена.
    Faulted,
}

impl WorkerStatus {
    /// `true` для [`WorkerStatus::Running`].
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    /// `true` для [`WorkerStatus::Stopped`].
    pub fn is_stopped(self) -> bool {
        matches!(self, Self::Stopped)
    }

    /// `true` для [`WorkerStatus::Faulted`].
    pub fn is_faulted(self) -> bool {
        matches!(self, Self::Faulted)
    }
}

/// Результат, передаваемый пользовательскому sink.
///
/// Не содержит `RawKeyEvent` и его флагов; `Debug` скрывает содержимое
/// физической клавиши.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WorkerOutput {
    /// Допустимое физическое нажатие.
    Physical(PhysicalKey),
    /// Текущее слово нужно инвалидировать.
    Invalidate(InvalidateReason),
    /// Очередь терминальна; дальнейшие события не обрабатываются.
    Terminal(TerminalCause),
}

impl WorkerOutput {
    /// Преобразует шаг [`StreamProcessor`] в результат для sink.
    pub fn from_step(step: Step) -> Self {
        match step {
            Step::Physical(key) => Self::Physical(key),
            Step::Invalidate(reason) => Self::Invalidate(reason),
            Step::Terminal(cause) => Self::Terminal(cause),
        }
    }

    /// `true` для [`WorkerOutput::Terminal`].
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal(_))
    }
}

impl From<Step> for WorkerOutput {
    fn from(step: Step) -> Self {
        Self::from_step(step)
    }
}

impl fmt::Debug for WorkerOutput {
    /// Содержимое [`PhysicalKey`] скрыто.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Physical(_) => f.write_str("WorkerOutput::Physical(..)"),
            Self::Invalidate(reason) => write!(f, "WorkerOutput::Invalidate({reason:?})"),
            Self::Terminal(cause) => write!(f, "WorkerOutput::Terminal({cause:?})"),
        }
    }
}

/// Отчёт завершённого worker-потока.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerReport {
    status: WorkerStatus,
    counters: WorkerCounters,
    terminal: Option<TerminalCause>,
}

impl WorkerReport {
    /// Итоговый статус worker-а.
    pub fn status(&self) -> WorkerStatus {
        self.status
    }

    /// Агрегированные счётчики [`StreamProcessor`]. Только числа.
    pub fn counters(&self) -> &WorkerCounters {
        &self.counters
    }

    /// Причина терминального состояния, если оно наступило.
    pub fn terminal_cause(&self) -> Option<TerminalCause> {
        self.terminal
    }

    fn faulted() -> Self {
        Self {
            status: WorkerStatus::Faulted,
            counters: WorkerCounters::default(),
            terminal: None,
        }
    }
}

struct WorkerShared {
    stop: AtomicBool,
    status: AtomicU8,
    thread: OnceLock<Thread>,
    parked: AtomicBool,
    park_count: AtomicU64,
    cycle_count: AtomicU64,
}

impl WorkerShared {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            status: AtomicU8::new(STATUS_RUNNING),
            thread: OnceLock::new(),
            parked: AtomicBool::new(false),
            park_count: AtomicU64::new(0),
            cycle_count: AtomicU64::new(0),
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    fn is_stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn status(&self) -> WorkerStatus {
        decode_status(self.status.load(Ordering::Acquire))
    }

    fn finish_stopped(&self) {
        let _ = self.status.compare_exchange(
            STATUS_RUNNING,
            STATUS_STOPPED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn finish_faulted(&self) {
        self.status.store(STATUS_FAULTED, Ordering::Release);
    }

    fn enter_park(&self) {
        self.park_count.fetch_add(1, Ordering::Relaxed);
        self.parked.store(true, Ordering::Release);
    }

    fn leave_park(&self) {
        self.parked.store(false, Ordering::Release);
    }
}

fn decode_status(value: u8) -> WorkerStatus {
    match value {
        STATUS_STOPPED => WorkerStatus::Stopped,
        STATUS_FAULTED => WorkerStatus::Faulted,
        _ => WorkerStatus::Running,
    }
}

/// Управляющий дескриптор worker-потока.
///
/// Клонируется и является `Send + Sync`; не владеет `JoinHandle` и не
/// освобождает [`Consumer`]. Остановка идемпотентна.
#[derive(Clone)]
pub struct WorkerHandle {
    shared: Arc<WorkerShared>,
}

impl WorkerHandle {
    /// Идемпотентно запрашивает остановку и будит спящий worker.
    pub fn stop(&self) {
        self.shared.request_stop();
    }

    /// Текущий статус worker-а.
    pub fn status(&self) -> WorkerStatus {
        self.shared.status()
    }

    /// `true`, если остановка уже запрошена.
    pub fn is_stop_requested(&self) -> bool {
        self.shared.is_stop_requested()
    }
}

impl fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("status", &self.status())
            .field("stop_requested", &self.is_stop_requested())
            .finish_non_exhaustive()
    }
}

/// Владелец worker-потока и его `JoinHandle`.
///
/// `Drop` запрашивает остановку и дожидается завершения потока; поток не
/// отделяется.
pub struct CaptureWorker {
    handle: WorkerHandle,
    join: Option<JoinHandle<WorkerThreadOutcome>>,
}

struct WorkerThreadOutcome {
    report: WorkerReport,
    consumer: Consumer,
}

type WorkerStartFailure<S> = (io::Error, Consumer, S);

impl CaptureWorker {
    /// Запускает worker с настройками по умолчанию, забирая [`Consumer`].
    pub fn start<S>(consumer: Consumer, sink: S) -> io::Result<Self>
    where
        S: FnMut(WorkerOutput) + Send + 'static,
    {
        Self::start_with_config(consumer, sink, WorkerConfig::default())
    }

    /// Запускает worker с явными настройками цикла.
    pub fn start_with_config<S>(
        consumer: Consumer,
        sink: S,
        config: WorkerConfig,
    ) -> io::Result<Self>
    where
        S: FnMut(WorkerOutput) + Send + 'static,
    {
        Self::start_with_config_checked(consumer, sink, config)
            .map_err(|(error, _consumer, _sink)| error)
    }

    /// Запускает worker с настройками по умолчанию, возвращая захваченные
    /// ресурсы при ошибке создания потока.
    pub(crate) fn start_checked<S>(
        consumer: Consumer,
        sink: S,
    ) -> Result<Self, WorkerStartFailure<S>>
    where
        S: FnMut(WorkerOutput) + Send + 'static,
    {
        Self::start_with_config_checked(consumer, sink, WorkerConfig::default())
    }

    /// Запускает worker с явными настройками, возвращая [`Consumer`] и sink
    /// при ошибке создания потока до запуска worker-потока.
    pub(crate) fn start_with_config_checked<S>(
        consumer: Consumer,
        sink: S,
        config: WorkerConfig,
    ) -> Result<Self, WorkerStartFailure<S>>
    where
        S: FnMut(WorkerOutput) + Send + 'static,
    {
        Self::start_with_config_inner(consumer, sink, config, spawn_worker_thread)
    }

    fn start_with_config_inner<S, F>(
        consumer: Consumer,
        sink: S,
        config: WorkerConfig,
        spawn: F,
    ) -> Result<Self, WorkerStartFailure<S>>
    where
        S: FnMut(WorkerOutput) + Send + 'static,
        F: FnOnce(
            Box<dyn FnOnce() -> WorkerThreadOutcome + Send + 'static>,
        ) -> io::Result<JoinHandle<WorkerThreadOutcome>>,
    {
        let shared = Arc::new(WorkerShared::new());
        let worker_shared = Arc::clone(&shared);
        // При ошибке создания потока замыкание уничтожается до запуска
        // worker-а; слот позволяет вернуть Consumer и sink вызывающему коду,
        // не освобождая их раньше подтверждённого завершения hook-потока.
        let startup = Arc::new(Mutex::new(Some((consumer, sink))));
        let worker_startup = Arc::clone(&startup);
        let task: Box<dyn FnOnce() -> WorkerThreadOutcome + Send + 'static> = Box::new(move || {
            let (consumer, sink) = worker_startup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("параметры worker-а должны быть доступны один раз");
            worker_entry(consumer, sink, config, worker_shared)
        });
        match spawn(task) {
            Ok(join) => {
                let _ = shared.thread.set(join.thread().clone());
                Ok(Self {
                    handle: WorkerHandle { shared },
                    join: Some(join),
                })
            }
            Err(error) => {
                let (consumer, sink) = startup
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .expect("параметры worker-а должны остаться при ошибке spawn");
                Err((error, consumer, sink))
            }
        }
    }

    /// Возвращает клонируемый управляющий дескриптор.
    pub fn handle(&self) -> WorkerHandle {
        self.handle.clone()
    }

    /// Текущий статус worker-а.
    pub fn status(&self) -> WorkerStatus {
        self.handle.status()
    }

    /// Идемпотентно запрашивает остановку worker-а.
    pub fn stop(&self) {
        self.handle.stop();
    }

    /// Запрашивает остановку, дожидается завершения потока и возвращает отчёт.
    pub fn join(mut self) -> WorkerReport {
        self.handle.stop();
        match self.join.take() {
            Some(join) => match join.join() {
                Ok(WorkerThreadOutcome { report, consumer }) => {
                    drop(consumer);
                    report
                }
                Err(_) => {
                    self.handle.shared.finish_faulted();
                    WorkerReport::faulted()
                }
            },
            None => WorkerReport {
                status: self.handle.status(),
                counters: WorkerCounters::default(),
                terminal: None,
            },
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.handle.stop();
        if let Some(join) = self.join.take() {
            match join.join() {
                Ok(WorkerThreadOutcome { consumer, .. }) => drop(consumer),
                Err(_) => self.handle.shared.finish_faulted(),
            }
        }
    }
}

impl fmt::Debug for CaptureWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureWorker")
            .field("status", &self.status())
            .field("stop_requested", &self.handle.is_stop_requested())
            .finish_non_exhaustive()
    }
}

fn spawn_worker_thread(
    task: Box<dyn FnOnce() -> WorkerThreadOutcome + Send + 'static>,
) -> io::Result<JoinHandle<WorkerThreadOutcome>> {
    thread::Builder::new()
        .name(WORKER_THREAD_NAME.to_string())
        .spawn(task)
}

fn worker_entry<S>(
    consumer: Consumer,
    sink: S,
    config: WorkerConfig,
    shared: Arc<WorkerShared>,
) -> WorkerThreadOutcome
where
    S: FnMut(WorkerOutput) + Send + 'static,
{
    let mut consumer = consumer;
    let mut sink = sink;
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        worker_main(&mut consumer, &mut sink, config, &shared)
    }));
    let report = match outcome {
        Ok(report) => report,
        Err(_) => {
            shared.finish_faulted();
            WorkerReport::faulted()
        }
    };
    // Consumer возвращается вместе с отчётом и остаётся внутри результата
    // потока до `join`/`Drop` владельца: паника или раннее завершение worker-а
    // не освобождает его раньше подтверждённого завершения hook-потока.
    WorkerThreadOutcome { report, consumer }
}

fn worker_main<S>(
    consumer: &mut Consumer,
    sink: &mut S,
    config: WorkerConfig,
    shared: &WorkerShared,
) -> WorkerReport
where
    S: FnMut(WorkerOutput) + Send + 'static,
{
    let mut processor = StreamProcessor::new();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        run_worker_loop(consumer, &mut processor, sink, &config, shared)
    }));
    let exit = match outcome {
        Ok(exit) => exit,
        Err(_) => LoopExit::Faulted,
    };
    match exit {
        LoopExit::Stopped | LoopExit::Terminal => shared.finish_stopped(),
        LoopExit::Faulted => shared.finish_faulted(),
    }
    WorkerReport {
        status: shared.status(),
        counters: *processor.counters(),
        terminal: processor.terminal_cause(),
    }
}

enum LoopExit {
    Stopped,
    Terminal,
    Faulted,
}

fn run_worker_loop<S>(
    consumer: &mut Consumer,
    processor: &mut StreamProcessor,
    sink: &mut S,
    config: &WorkerConfig,
    shared: &WorkerShared,
) -> LoopExit
where
    S: FnMut(WorkerOutput) + Send + 'static,
{
    loop {
        if shared.is_stop_requested() {
            return LoopExit::Stopped;
        }
        shared.cycle_count.fetch_add(1, Ordering::Relaxed);
        let before = *processor.counters();
        let steps = processor.poll(consumer, config.poll_budget);
        let after = *processor.counters();
        if steps.is_empty() {
            if shared.is_stop_requested() {
                return LoopExit::Stopped;
            }
            let popped = after.pops().saturating_sub(before.pops());
            let events = after.events().saturating_sub(before.events());
            if events == popped && popped == config.poll_budget as u64 {
                // Бюджет исчерпан событиями без шагов: очередь может быть не пуста.
                continue;
            }
            shared.enter_park();
            thread::park_timeout(config.park_timeout);
            shared.leave_park();
            continue;
        }
        for step in steps {
            if shared.is_stop_requested() {
                return LoopExit::Stopped;
            }
            let output = WorkerOutput::from_step(step);
            let terminal = output.is_terminal();
            if catch_unwind(AssertUnwindSafe(|| sink(output))).is_err() {
                return LoopExit::Faulted;
            }
            if shared.is_stop_requested() {
                return LoopExit::Stopped;
            }
            if terminal {
                return LoopExit::Terminal;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use als_core::key::Modifiers;
    use als_core::modifier::TrustedSnapshot;
    use als_core::queue::channel;
    use als_core::raw_key::RawKeyEvent;
    use als_core::stream::{InvalidateReason, Step, StreamProcessor, TerminalCause};

    use super::*;

    fn event(vk: u8) -> RawKeyEvent {
        RawKeyEvent::from_hook_fields(u32::from(vk), 0x1E, 0).unwrap()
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

    fn join_with_timeout(worker: CaptureWorker) -> WorkerReport {
        let (tx, rx) = mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = tx.send(worker.join());
        });
        let report = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker did not terminate");
        joiner.join().expect("joiner thread");
        report
    }

    fn long_park_config(poll_budget: usize) -> WorkerConfig {
        WorkerConfig::new(poll_budget, Duration::from_secs(3600)).unwrap()
    }

    #[test]
    fn config_validation_and_output_conversion() {
        assert_eq!(WorkerConfig::default().poll_budget(), DEFAULT_POLL_BUDGET);
        assert_eq!(WorkerConfig::default().park_timeout(), DEFAULT_PARK_TIMEOUT);
        assert_eq!(
            WorkerConfig::new(0, Duration::from_millis(1)),
            Err(WorkerConfigError::ZeroPollBudget)
        );
        assert_eq!(
            WorkerConfig::new(1, Duration::ZERO),
            Err(WorkerConfigError::ZeroParkTimeout)
        );
        let config = WorkerConfig::new(1, Duration::from_millis(1)).unwrap();
        assert_eq!(config.poll_budget(), 1);
        assert_eq!(config.park_timeout(), Duration::from_millis(1));

        let output = WorkerOutput::from(Step::Terminal(TerminalCause::Overflowed));
        assert_eq!(output, WorkerOutput::Terminal(TerminalCause::Overflowed));
        assert!(output.is_terminal());
        let output = WorkerOutput::from(Step::Terminal(TerminalCause::Corrupted));
        assert_eq!(output, WorkerOutput::Terminal(TerminalCause::Corrupted));
        assert!(output.is_terminal());
        let output = WorkerOutput::from_step(Step::Invalidate(InvalidateReason::Injected));
        assert_eq!(output, WorkerOutput::Invalidate(InvalidateReason::Injected));
        assert!(!output.is_terminal());
    }

    #[test]
    fn starts_and_processes_events_on_worker_thread() {
        let (mut producer, consumer) = channel(8).unwrap();
        let (tx, rx) = mpsc::channel();
        let caller = thread::current().id();
        let sink = move |output: WorkerOutput| {
            tx.send((thread::current().id(), output)).unwrap();
        };

        let worker = CaptureWorker::start(consumer, sink).unwrap();
        assert_eq!(worker.status(), WorkerStatus::Running);
        assert_eq!(worker.handle().status(), WorkerStatus::Running);
        producer.push(event(0x41)).unwrap();

        let (sink_thread, output) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sink output");
        assert_ne!(sink_thread, caller, "sink must run on the worker thread");
        assert_eq!(
            output,
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().events(), 1);
        assert_eq!(report.counters().invalidates(), 1);
        assert_eq!(report.counters().physical_keys(), 0);
        assert_eq!(report.counters().terminal_steps(), 0);
    }

    #[test]
    fn consumer_is_owned_by_worker_and_handle_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_clone<T: Clone>() {}
        assert_send::<CaptureWorker>();
        assert_send::<WorkerOutput>();
        assert_send_sync::<WorkerHandle>();
        assert_send_sync::<WorkerReport>();
        assert_clone::<WorkerHandle>();

        let (mut producer, consumer) = channel(8).unwrap();
        let (tx, rx) = mpsc::channel();
        let sink = move |output: WorkerOutput| {
            let _ = tx.send(output);
        };
        let worker = CaptureWorker::start(consumer, sink).unwrap();
        let handle = worker.handle();
        producer.push(event(0x42)).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("worker output"),
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );
        assert_eq!(worker.status(), WorkerStatus::Running);
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!handle.is_stop_requested());

        let (report_tx, report_rx) = mpsc::channel();
        let joiner = thread::spawn(move || {
            let _ = report_tx.send(worker.join());
        });
        handle.stop();
        let report = report_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker report");
        joiner.join().unwrap();
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().events(), 1);
    }

    #[test]
    fn poll_budget_bounds_batches_until_idle() {
        let (mut producer, consumer) = channel(16).unwrap();
        for vk in 0x41..=0x45 {
            producer.push(event(vk)).unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let sink_calls = Arc::clone(&calls);
        let sink = move |_output: WorkerOutput| {
            sink_calls.fetch_add(1, Ordering::AcqRel);
        };

        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(2)).unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.shared.parked.load(Ordering::Acquire),
            "worker to park after draining",
        );
        assert_eq!(calls.load(Ordering::Acquire), 1);

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().polls(), 3);
        assert_eq!(report.counters().pops(), 6);
        assert_eq!(report.counters().events(), 5);
        assert_eq!(report.counters().invalidates(), 1);
        assert_eq!(report.counters().physical_keys(), 0);
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn empty_queue_parks_without_busy_loop() {
        let (_producer, consumer) = channel(8).unwrap();
        let worker = CaptureWorker::start_with_config(
            consumer,
            |_output: WorkerOutput| {},
            long_park_config(2),
        )
        .unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.shared.parked.load(Ordering::Acquire),
            "worker to park on empty queue",
        );
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert_eq!(handle.shared.cycle_count.load(Ordering::Acquire), 1);
        assert_eq!(handle.shared.park_count.load(Ordering::Acquire), 1);

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().polls(), 1);
        assert_eq!(report.counters().pops(), 1);
        assert_eq!(report.counters().events(), 0);
        assert_eq!(handle.shared.cycle_count.load(Ordering::Acquire), 1);
        assert_eq!(handle.shared.park_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn stop_unparks_parked_worker() {
        let (_producer, consumer) = channel(1).unwrap();
        let worker = CaptureWorker::start_with_config(
            consumer,
            |_output: WorkerOutput| {},
            long_park_config(1),
        )
        .unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.shared.parked.load(Ordering::Acquire),
            "worker to park before stop",
        );

        handle.stop();
        wait_until(
            || handle.status().is_stopped(),
            "parked worker to stop after unpark",
        );
        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().polls(), 1);
        assert_eq!(handle.status(), WorkerStatus::Stopped);
    }

    #[test]
    fn join_stops_parked_worker_and_confirms_termination() {
        let (_producer, consumer) = channel(1).unwrap();
        let worker = CaptureWorker::start_with_config(
            consumer,
            |_output: WorkerOutput| {},
            long_park_config(1),
        )
        .unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.shared.parked.load(Ordering::Acquire),
            "worker to park before join",
        );
        assert_eq!(handle.status(), WorkerStatus::Running);
        assert!(!handle.is_stop_requested());

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        assert!(handle.is_stop_requested());
        assert_eq!(report.counters().polls(), 1);
    }

    #[test]
    fn stop_is_idempotent_and_prevents_new_processing() {
        let (mut producer, consumer) = channel(8).unwrap();
        for vk in [0x41, 0x42, 0x43] {
            producer.push(event(vk)).unwrap();
        }
        let (handle_tx, handle_rx) = mpsc::channel::<WorkerHandle>();
        let (done_tx, done_rx) = mpsc::channel::<WorkerOutput>();
        let calls = Arc::new(AtomicUsize::new(0));
        let sink_calls = Arc::clone(&calls);
        let sink = move |output: WorkerOutput| {
            let call = sink_calls.fetch_add(1, Ordering::AcqRel) + 1;
            if call == 1 {
                let handle = handle_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("handle in sink");
                handle.stop();
                handle.stop();
            }
            let _ = done_tx.send(output);
        };

        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(1)).unwrap();
        let handle = worker.handle();
        handle_tx.send(handle.clone()).unwrap();

        let output = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first output");
        assert_eq!(
            output,
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );
        wait_until(
            || handle.status().is_stopped(),
            "worker to stop after sink requested stop",
        );
        for _ in 0..3 {
            handle.stop();
            worker.stop();
        }
        let extra = handle.clone();
        thread::spawn(move || extra.stop()).join().unwrap();
        assert_eq!(handle.status(), WorkerStatus::Stopped);

        let report = join_with_timeout(worker);
        handle.stop();
        assert_eq!(handle.status(), WorkerStatus::Stopped);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.counters().polls(), 1);
        assert_eq!(report.counters().pops(), 1);
        assert_eq!(report.counters().events(), 1);
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert!(done_rx.try_recv().is_err());
    }

    #[test]
    fn sink_panic_faults_worker_and_halts_processing() {
        let (mut producer, consumer) = channel(8).unwrap();
        for vk in [0x41, 0x42, 0x43] {
            producer.push(event(vk)).unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let sink_calls = Arc::clone(&calls);
        let sink = move |_output: WorkerOutput| {
            sink_calls.fetch_add(1, Ordering::AcqRel);
            panic!("mock sink panic");
        };

        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(1)).unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.status().is_faulted(),
            "worker to enter Faulted after sink panic",
        );
        handle.stop();
        handle.stop();
        assert_eq!(handle.status(), WorkerStatus::Faulted);

        let _ = producer.push(event(0x44));
        let report = join_with_timeout(worker);
        handle.stop();
        assert_eq!(report.status(), WorkerStatus::Faulted);
        assert_eq!(handle.status(), WorkerStatus::Faulted);
        assert_eq!(report.counters().polls(), 1);
        assert_eq!(report.counters().pops(), 1);
        assert_eq!(report.counters().events(), 1);
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn terminal_step_is_delivered_and_worker_stops() {
        let (mut producer, consumer) = channel(2).unwrap();
        producer.push(event(0x41)).unwrap();
        let (out_tx, out_rx) = mpsc::channel::<WorkerOutput>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let mut first = true;
        let sink = move |output: WorkerOutput| {
            out_tx.send(output).unwrap();
            if first {
                first = false;
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release first sink call");
            }
        };

        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(1)).unwrap();
        let handle = worker.handle();
        let first_output = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first output");
        assert_eq!(
            first_output,
            WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
        );

        producer.push(event(0x42)).unwrap();
        producer.push(event(0x43)).unwrap();
        assert!(producer.push(event(0x44)).is_err());
        release_tx.send(()).unwrap();

        let second_output = out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("terminal output");
        assert_eq!(
            second_output,
            WorkerOutput::Terminal(TerminalCause::Overflowed)
        );
        wait_until(
            || handle.status().is_stopped(),
            "worker to stop after terminal step",
        );

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.terminal_cause(), Some(TerminalCause::Overflowed));
        assert_eq!(report.counters().events(), 1);
        assert_eq!(report.counters().invalidates(), 1);
        assert_eq!(report.counters().terminal_steps(), 1);
        assert_eq!(report.counters().polls(), 2);
        assert_eq!(report.counters().pops(), 2);
        assert!(out_rx.try_recv().is_err());
    }

    #[test]
    fn terminal_on_empty_overflow_stops_worker_without_events() {
        let (mut producer, consumer) = channel(1).unwrap();
        producer.push(event(0x41)).unwrap();
        assert!(producer.push(event(0x42)).is_err());
        let (out_tx, out_rx) = mpsc::channel();
        let sink = move |output: WorkerOutput| {
            out_tx.send(output).unwrap();
        };

        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(4)).unwrap();
        let handle = worker.handle();
        assert_eq!(
            out_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("terminal output"),
            WorkerOutput::Terminal(TerminalCause::Overflowed)
        );
        wait_until(
            || handle.status().is_stopped(),
            "worker to stop on terminal overflow",
        );

        let report = join_with_timeout(worker);
        assert_eq!(report.status(), WorkerStatus::Stopped);
        assert_eq!(report.terminal_cause(), Some(TerminalCause::Overflowed));
        assert_eq!(report.counters().polls(), 1);
        assert_eq!(report.counters().pops(), 1);
        assert_eq!(report.counters().events(), 0);
        assert_eq!(report.counters().terminal_steps(), 1);
    }

    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn dropping_worker_stops_joins_and_releases_sink() {
        let (_producer, consumer) = channel(1).unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let sink = move |_output: WorkerOutput| {
            let _ = &probe;
        };
        let worker = CaptureWorker::start_with_config(consumer, sink, long_park_config(1)).unwrap();
        let handle = worker.handle();
        wait_until(
            || handle.shared.parked.load(Ordering::Acquire),
            "worker to park before drop",
        );
        assert!(!dropped.load(Ordering::Acquire));

        drop(worker);
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(handle.status(), WorkerStatus::Stopped);
    }

    #[test]
    fn debug_redacts_key_contents() {
        let (mut producer, mut consumer) = channel(4).unwrap();
        producer.push(event(0x41)).unwrap();
        let mut processor = StreamProcessor::new();
        processor.provide_snapshot(TrustedSnapshot {
            modifiers: Modifiers::default(),
            caps_key_held: false,
        });
        let steps = processor.poll(&mut consumer, 1);
        let Step::Physical(key) = steps[0] else {
            panic!("expected physical key");
        };
        let output = WorkerOutput::Physical(key);
        let rendered = format!("{output:?}");
        assert_eq!(rendered, "WorkerOutput::Physical(..)");
        for secret in ["0x41", "65", "30", "left_shift", "caps"] {
            assert!(!rendered.contains(secret), "Debug leaked {secret}");
        }
        assert_eq!(
            format!(
                "{:?}",
                WorkerOutput::Invalidate(InvalidateReason::ModifiersUncertain)
            ),
            "WorkerOutput::Invalidate(ModifiersUncertain)"
        );
        assert_eq!(
            format!("{:?}", WorkerOutput::Terminal(TerminalCause::Overflowed)),
            "WorkerOutput::Terminal(Overflowed)"
        );
    }

    #[test]
    fn startup_spawn_failure_returns_consumer_and_sink_without_dropping() {
        let (_producer, consumer) = channel(8).unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let probe = DropProbe(Arc::clone(&dropped));
        let sink = move |_output: WorkerOutput| {
            let _ = &probe;
        };
        let result = CaptureWorker::start_with_config_inner(
            consumer,
            sink,
            WorkerConfig::default(),
            |task| {
                drop(task);
                Err(std::io::Error::other("mock worker spawn failure"))
            },
        );

        match result {
            Ok(_) => panic!("запуск worker-а должен завершиться ошибкой"),
            Err((error, consumer, sink)) => {
                assert!(error.to_string().contains("mock worker spawn failure"));
                assert_eq!(consumer.capacity(), 8);
                assert!(
                    !dropped.load(Ordering::Acquire),
                    "Consumer и sink должны быть возвращены до освобождения"
                );
                drop(consumer);
                drop(sink);
                assert!(
                    dropped.load(Ordering::Acquire),
                    "sink освобождается только после решения вызывающего кода"
                );
            }
        }
    }
}
