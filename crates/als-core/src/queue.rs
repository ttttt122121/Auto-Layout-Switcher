//! Ограниченная SPSC-очередь [`RawKeyEvent`] со «sticky overflow».
//!
//! Один producer (в будущем — поток `WH_KEYBOARD_LL`) и один consumer (worker).
//! Очередь не блокирует, не использует mutex и ввод-вывод, не выделяет память
//! при `push`/`pop` и не содержит `unsafe`. Память выделяется один раз при
//! создании. К Windows hook очередь пока не подключена.
//!
//! # Безопасный API
//!
//! [`channel`] возвращает пару [`Producer`] и [`Consumer`]. Оба не
//! клонируются, а операции принимают `&mut self`, поэтому второго producer
//! или consumer получить нельзя. Оба типа `Send`: их можно передать в разные
//! потоки.
//!
//! # Структура
//!
//! Кольцевой буфер из `capacity` слотов `AtomicU64`. В слоте лежит только
//! результат [`RawKeyEvent::pack`] (метаданных в зарезервированных битах нет;
//! разорванных чтений быть не может, потому что слот читается одной атомарной
//! операцией). `head` — число извлечённых событий, `tail` — число
//! опубликованных; оба растут монотонно и обрезаются по модулю `2^N`
//! (`wrapping`), номер слота — `index & (capacity - 1)`. Поэтому ёмкость —
//! степень двойки: иначе при переходе счётчика через максимум нарушилась бы
//! связь «индекс → слот». Очередь заполнена при `tail - head == capacity`, пуста
//! при `tail == head`.
//!
//! # Порядок памяти
//!
//! * `push`: сначала `slot.store(Relaxed)`, затем `tail.store(Release)`.
//!   Запись `Release` публикует слот: consumer, прочитавший этот `tail` через
//!   `Acquire`, гарантированно увидит содержимое слота. Свободное место
//!   producer определяет по `head.load(Acquire)`: `Acquire` пары с
//!   `head.store(Release)` consumer-а гарантирует, что consumer уже закончил
//!   чтение слота, прежде чем producer его перезапишет.
//! * `pop`: `tail.load(Acquire)`, затем `slot.load(Relaxed)`, затем
//!   `head.store(Release)` (освобождает слот).
//! * `head` пишет только consumer, `tail` — только producer; каждая сторона
//!   читает собственный счётчик из локальной копии без атомарной операции.
//!
//! # Sticky overflow
//!
//! Если producer видит заполненную очередь, он выполняет
//! `overflowed.store(true, Release)` и больше **никогда** не публикует события
//! этой очереди (локальный признак producer-а проверяется раньше всего, даже
//! если consumer потом освободил место). Событие, не поместившееся в очередь,
//! теряется, а всё опубликованное раньше его предшествует. Флаг не
//! сбрасывается: новая сессия — это новая пара из [`channel`], создаваемая вне
//! callback.
//!
//! Consumer в начале **каждого** `pop` читает `overflowed.load(Acquire)`.
//! Если флаг установлен, возвращается [`Pop::Overflowed`] — навсегда, а ещё
//! не извлечённые события не выдаются (после потери состояние потока событий
//! недостоверно, поэтому consumer останавливается сразу, а не дочитывает
//! остаток). Событие, которое consumer уже извлёк раньше, обрабатывается им
//! как обычно. Если consumer прочитал флаг `false`, а producer переполнил
//! очередь сразу после этого, consumer может получить ещё одно событие из
//! опубликованной части, но следующий `pop` увидит флаг. Пустая очередь после
//! переполнения невозможна как «обычная пустая»: флаг проверяется до
//! проверки пустоты, и consumer не может бесконечно получать [`Pop::Empty`].
//!
//! Переполнение объявляется при `tail - head == capacity` на момент
//! проверки; если consumer освободит слот сразу после неё, переполнение всё
//! равно остаётся терминальным (ложное срабатывание допустимо: оно только
//! консервативно).
//!
//! # Потеря синхронизации без переполнения
//!
//! [`Producer::mark_lost`] переводит очередь в то же sticky-терминальное
//! состояние, что и переполнение, когда producer потерял синхронизацию иначе
//! (например, получил событие, которое нельзя декодировать). Операция
//! идемпотентна, не выделяет память, не блокирует и ничего не пишет в слоты:
//! формат слота и раскладка очереди не меняются. После неё `push` всегда
//! возвращает [`Overflowed`], а consumer получает [`Pop::Overflowed`] и не
//! дочитывает ещё не извлечённые события. Состояния «потеря» и «переполнение»
//! не различаются: оба означают, что поток событий недостоверен.
//!
//! # Приватность
//!
//! `Debug` обеих сторон показывает только ёмкость и признак переполнения.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::raw_key::RawKeyEvent;

/// Максимальная ёмкость очереди (слотов).
pub const MAX_CAPACITY: usize = 1 << 16;

/// Ошибка создания очереди.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// Ёмкость не степень двойки, равна нулю или больше [`MAX_CAPACITY`].
    InvalidCapacity,
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ёмкость очереди должна быть степенью двойки от 1 до MAX_CAPACITY")
    }
}

impl std::error::Error for QueueError {}

/// Событие не опубликовано: очередь переполнена (терминальное состояние).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overflowed;

impl fmt::Display for Overflowed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("очередь переполнена")
    }
}

impl std::error::Error for Overflowed {}

/// Результат [`Consumer::pop`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pop {
    /// Следующее событие в порядке публикации.
    Event(RawKeyEvent),
    /// Событий сейчас нет. Состояние временное: producer ещё может
    /// опубликовать события, переполнения не было.
    Empty,
    /// Терминальное состояние: события были потеряны. Больше событий этой
    /// очереди не выдаётся; обработку нужно остановить.
    Overflowed,
    /// Терминальное состояние: в слоте оказалось значение, которое не
    /// распаковывается. Достижимо только при ошибке в самой очереди, так как
    /// producer пишет лишь результат `pack()`.
    Corrupted,
}

impl fmt::Debug for Pop {
    /// Содержимое события скрыто.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Event(_) => "Pop::Event(..)",
            Self::Empty => "Pop::Empty",
            Self::Overflowed => "Pop::Overflowed",
            Self::Corrupted => "Pop::Corrupted",
        })
    }
}

/// Общее состояние. Счётчики разнесены по смыслу: `tail` пишет только
/// producer, `head` — только consumer.
struct Shared {
    slots: Box<[AtomicU64]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    overflowed: AtomicBool,
}

/// Создаёт очередь. `capacity` — степень двойки от 1 до [`MAX_CAPACITY`].
pub fn channel(capacity: usize) -> Result<(Producer, Consumer), QueueError> {
    channel_at(capacity, 0)
}

/// Как [`channel`], но счётчики начинаются с `start` (для проверки перехода
/// счётчиков через максимум).
fn channel_at(capacity: usize, start: usize) -> Result<(Producer, Consumer), QueueError> {
    if capacity == 0 || capacity > MAX_CAPACITY || !capacity.is_power_of_two() {
        return Err(QueueError::InvalidCapacity);
    }
    let shared = Arc::new(Shared {
        slots: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
        mask: capacity - 1,
        head: AtomicUsize::new(start),
        tail: AtomicUsize::new(start),
        overflowed: AtomicBool::new(false),
    });
    Ok((
        Producer {
            shared: Arc::clone(&shared),
            tail: start,
            overflowed: false,
        },
        Consumer {
            shared,
            head: start,
            terminal: None,
        },
    ))
}

/// Единственный producer очереди.
pub struct Producer {
    shared: Arc<Shared>,
    /// Локальная копия `tail`: пишет только producer.
    tail: usize,
    /// Локальный признак: переполнение уже объявлено, публикаций больше нет.
    overflowed: bool,
}

impl Producer {
    /// Публикует событие. Не блокирует и не выделяет память.
    ///
    /// При заполненной очереди объявляет sticky overflow и возвращает
    /// [`Overflowed`]; после этого (как и после [`Producer::mark_lost`]) любые
    /// вызовы возвращают [`Overflowed`], а очередь не изменяется.
    pub fn push(&mut self, event: RawKeyEvent) -> Result<(), Overflowed> {
        if self.overflowed {
            return Err(Overflowed);
        }
        let head = self.shared.head.load(Ordering::Acquire);
        if self.tail.wrapping_sub(head) > self.shared.mask {
            // Заполнена. Флаг публикуется Release: всё опубликованное раньше
            // видно consumer-у, увидевшему флаг.
            self.overflowed = true;
            self.shared.overflowed.store(true, Ordering::Release);
            return Err(Overflowed);
        }
        let slot = &self.shared.slots[self.tail & self.shared.mask];
        slot.store(event.pack(), Ordering::Relaxed);
        self.tail = self.tail.wrapping_add(1);
        self.shared.tail.store(self.tail, Ordering::Release);
        Ok(())
    }

    /// Объявляет потерю синхронизации: переводит очередь в то же sticky
    /// терминальное состояние, что и переполнение.
    ///
    /// Используется, когда producer получил событие, которое нельзя
    /// представить (недекодируемое), и поток событий больше нельзя считать
    /// достоверным. Семантика:
    ///
    /// * идемпотентна: повторный вызов, а также вызов после переполнения
    ///   ничего не меняет;
    /// * после вызова [`Producer::push`] всегда возвращает [`Overflowed`] и не
    ///   публикует событий, даже если consumer освободил место;
    /// * consumer получает [`Pop::Overflowed`] и не извлекает ещё не
    ///   прочитанные опубликованные события; уже извлечённые до обнаружения
    ///   флага обрабатываются как обычно;
    /// * работает на пустой, частично и полностью заполненной очереди;
    /// * не выделяет память, не блокирует, не пишет в слоты (формат
    ///   [`RawKeyEvent::pack`] и раскладка очереди не затрагиваются).
    ///
    /// Флаг не сбрасывается: новая сессия — новая пара из [`channel`].
    pub fn mark_lost(&mut self) {
        if self.overflowed {
            return;
        }
        // Release: всё опубликованное раньше видно consumer-у, увидевшему флаг.
        self.overflowed = true;
        self.shared.overflowed.store(true, Ordering::Release);
    }

    /// Ёмкость очереди.
    pub fn capacity(&self) -> usize {
        self.shared.mask + 1
    }

    /// `true`, если этот producer уже перешёл в терминальное состояние:
    /// объявил переполнение или потерю синхронизации ([`Producer::mark_lost`]).
    pub fn is_overflowed(&self) -> bool {
        self.overflowed
    }
}

impl fmt::Debug for Producer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.capacity())
            .field("overflowed", &self.overflowed)
            .finish()
    }
}

/// Единственный consumer очереди.
pub struct Consumer {
    shared: Arc<Shared>,
    /// Локальная копия `head`: пишет только consumer.
    head: usize,
    /// Терминальное состояние, уже объявленное этим consumer-ом.
    terminal: Option<Pop>,
}

impl Consumer {
    /// Извлекает следующее событие. Не блокирует и не выделяет память.
    ///
    /// Сначала проверяется `overflowed`: при переполнении возвращается
    /// [`Pop::Overflowed`] (и возвращается всегда, даже если в очереди ещё
    /// остались опубликованные события). Только потом проверяется
    /// пустота.
    pub fn pop(&mut self) -> Pop {
        if let Some(terminal) = self.terminal {
            return terminal;
        }
        if self.shared.overflowed.load(Ordering::Acquire) {
            self.terminal = Some(Pop::Overflowed);
            return Pop::Overflowed;
        }
        let tail = self.shared.tail.load(Ordering::Acquire);
        if tail == self.head {
            return Pop::Empty;
        }
        let packed = self.shared.slots[self.head & self.shared.mask].load(Ordering::Relaxed);
        self.head = self.head.wrapping_add(1);
        self.shared.head.store(self.head, Ordering::Release);
        match RawKeyEvent::unpack(packed) {
            Ok(event) => Pop::Event(event),
            Err(_) => {
                self.terminal = Some(Pop::Corrupted);
                Pop::Corrupted
            }
        }
    }

    /// Ёмкость очереди.
    pub fn capacity(&self) -> usize {
        self.shared.mask + 1
    }

    /// `true`, если переполнение уже обнаружено этим consumer-ом.
    pub fn is_overflowed(&self) -> bool {
        self.terminal == Some(Pop::Overflowed)
    }
}

impl fmt::Debug for Consumer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer")
            .field("capacity", &self.capacity())
            .field("overflowed", &self.is_overflowed())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Событие с номером `i`; соседние номера различаются.
    fn event(i: usize) -> RawKeyEvent {
        let vk = (i % 254) as u32 + 1;
        let scan = ((i / 254) % 256) as u32;
        let flags = if (i / (254 * 256)) % 2 == 1 { 0x80 } else { 0 };
        RawKeyEvent::from_hook_fields(vk, scan, flags).unwrap()
    }

    fn expect_event(consumer: &mut Consumer, i: usize) {
        assert_eq!(consumer.pop(), Pop::Event(event(i)), "event {i}");
    }

    #[test]
    fn fifo_order() {
        let (mut tx, mut rx) = channel(8).unwrap();
        for i in 0..5 {
            tx.push(event(i)).unwrap();
        }
        for i in 0..5 {
            expect_event(&mut rx, i);
        }
        assert_eq!(rx.pop(), Pop::Empty);
    }

    #[test]
    fn empty_queue_is_empty_repeatedly_before_overflow() {
        let (_tx, mut rx) = channel(4).unwrap();
        for _ in 0..10 {
            assert_eq!(rx.pop(), Pop::Empty);
        }
        assert!(!rx.is_overflowed());
    }

    #[test]
    fn fills_to_capacity_without_overflow() {
        let (mut tx, mut rx) = channel(4).unwrap();
        for i in 0..4 {
            assert_eq!(tx.push(event(i)), Ok(()));
        }
        assert!(!tx.is_overflowed());
        for i in 0..4 {
            expect_event(&mut rx, i);
        }
    }

    #[test]
    fn push_into_full_queue_overflows() {
        let (mut tx, _rx) = channel(4).unwrap();
        for i in 0..4 {
            tx.push(event(i)).unwrap();
        }
        assert_eq!(tx.push(event(4)), Err(Overflowed));
        assert!(tx.is_overflowed());
    }

    #[test]
    fn overflow_is_sticky_and_not_reset_by_itself() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        for _ in 0..5 {
            assert_eq!(rx.pop(), Pop::Overflowed);
            assert!(rx.is_overflowed());
        }
        assert!(tx.is_overflowed());
    }

    #[test]
    fn producer_never_publishes_after_overflow() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        let tail_at_overflow = tx.shared.tail.load(Ordering::Relaxed);
        // Имитация: consumer освободил место уже после переполнения.
        tx.shared.head.store(2, Ordering::Release);
        for i in 3..10 {
            assert_eq!(tx.push(event(i)), Err(Overflowed));
        }
        assert_eq!(tx.shared.tail.load(Ordering::Relaxed), tail_at_overflow);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn conservative_false_overflow_from_stale_head_is_terminal() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        expect_event(&mut rx, 0);
        let head_after_pop = tx.shared.head.load(Ordering::Acquire);
        assert_eq!(head_after_pop, 1);

        // Имитация устаревшего чтения head: producer видит 0, хотя consumer уже
        // освободил слот (в реальном запуске Release мог ещё не стать видимым).
        tx.shared.head.store(0, Ordering::Release);
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        assert!(tx.is_overflowed());

        // Даже когда producer снова видит актуальный head, ложное переполнение
        // остаётся терминальным и не перезаписывает непрочитанный слот.
        tx.shared.head.store(head_after_pop, Ordering::Release);
        assert_eq!(tx.push(event(3)), Err(Overflowed));
        assert_eq!(tx.shared.tail.load(Ordering::Acquire), 2);
        assert_eq!(tx.shared.slots[0].load(Ordering::Relaxed), event(0).pack());
        assert_eq!(tx.shared.slots[1].load(Ordering::Relaxed), event(1).pack());
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert!(tx.is_overflowed());
    }

    #[test]
    fn consumer_detects_overflow_before_emptiness() {
        let (mut tx, mut rx) = channel(1).unwrap();
        tx.push(event(0)).unwrap();
        assert_eq!(tx.push(event(1)), Err(Overflowed));
        // Опубликованное до переполнения событие не выдаётся: consumer
        // останавливается сразу при обнаружении флага.
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn event_extracted_before_overflow_is_delivered() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        expect_event(&mut rx, 0);
        tx.push(event(1)).unwrap();
        tx.push(event(2)).unwrap();
        assert_eq!(tx.push(event(3)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn no_events_exist_after_overflowed_one() {
        let (mut tx, mut rx) = channel(2).unwrap();
        let mut published = 0;
        for i in 0..10 {
            if tx.push(event(i)).is_ok() {
                published += 1;
            }
        }
        assert_eq!(published, 2);
        assert_eq!(tx.shared.tail.load(Ordering::Relaxed), 2);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn wraparound_of_slot_indices() {
        let (mut tx, mut rx) = channel(4).unwrap();
        for round in 0..100 {
            for k in 0..3 {
                tx.push(event(round * 3 + k)).unwrap();
            }
            for k in 0..3 {
                expect_event(&mut rx, round * 3 + k);
            }
            assert_eq!(rx.pop(), Pop::Empty);
        }
        assert!(!tx.is_overflowed());
    }

    #[test]
    fn counters_wrap_around_usize_max() {
        let (mut tx, mut rx) = channel_at(4, usize::MAX - 5).unwrap();
        for i in 0..40 {
            tx.push(event(i)).unwrap();
            tx.push(event(1000 + i)).unwrap();
            expect_event(&mut rx, i);
            expect_event(&mut rx, 1000 + i);
        }
        assert_eq!(rx.pop(), Pop::Empty);
        // Заполнение и переполнение тоже корректны при переходе через максимум.
        let (mut tx, mut rx) = channel_at(4, usize::MAX - 1).unwrap();
        for i in 0..4 {
            tx.push(event(i)).unwrap();
        }
        assert_eq!(tx.push(event(4)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn capacity_boundaries() {
        assert_eq!(channel(0).unwrap_err(), QueueError::InvalidCapacity);
        for bad in [3, 5, 6, 7, 12, 1000, MAX_CAPACITY - 1, MAX_CAPACITY + 1] {
            assert_eq!(
                channel(bad).unwrap_err(),
                QueueError::InvalidCapacity,
                "{bad}"
            );
        }
        assert_eq!(
            channel(MAX_CAPACITY * 2).unwrap_err(),
            QueueError::InvalidCapacity
        );
        for good in [1, 2, 4, 1024, MAX_CAPACITY] {
            let (tx, rx) = channel(good).unwrap();
            assert_eq!(tx.capacity(), good);
            assert_eq!(rx.capacity(), good);
        }
    }

    #[test]
    fn capacity_one_works() {
        let (mut tx, mut rx) = channel(1).unwrap();
        for i in 0..10 {
            tx.push(event(i)).unwrap();
            expect_event(&mut rx, i);
            assert_eq!(rx.pop(), Pop::Empty);
        }
    }

    #[test]
    fn max_capacity_holds_all_events_in_order() {
        let (mut tx, mut rx) = channel(MAX_CAPACITY).unwrap();
        for i in 0..MAX_CAPACITY {
            tx.push(event(i)).unwrap();
        }
        assert!(!tx.is_overflowed());
        for i in 0..MAX_CAPACITY {
            expect_event(&mut rx, i);
        }
        assert_eq!(rx.pop(), Pop::Empty);
        // После заполнения и опустошения кольца индекс слота снова начинается с нуля.
        tx.push(event(MAX_CAPACITY)).unwrap();
        expect_event(&mut rx, MAX_CAPACITY);
    }

    #[test]
    fn overflow_wins_over_empty_after_queue_was_drained() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        expect_event(&mut rx, 0);
        expect_event(&mut rx, 1);
        assert_eq!(rx.pop(), Pop::Empty);

        // Устаревшее чтение head: producer видит полную очередь, хотя
        // consumer уже извлёк всё.
        tx.shared.head.store(0, Ordering::Release);
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        tx.shared.head.store(2, Ordering::Release);

        // После переполнения пустая очередь не должна выглядеть обычной.
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn overflow_does_not_overwrite_unread_slots() {
        let (mut tx, _rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        let tail_before = tx.shared.tail.load(Ordering::Relaxed);
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        assert_eq!(tx.shared.tail.load(Ordering::Relaxed), tail_before);
        assert_eq!(tx.shared.slots[0].load(Ordering::Relaxed), event(0).pack());
        assert_eq!(tx.shared.slots[1].load(Ordering::Relaxed), event(1).pack());
    }

    #[test]
    fn stored_values_are_exactly_pack_output() {
        let (mut tx, _rx) = channel(2).unwrap();
        let e = event(12345);
        tx.push(e).unwrap();
        assert_eq!(tx.shared.slots[0].load(Ordering::Relaxed), e.pack());
    }

    #[test]
    fn corrupted_slot_is_terminal_not_converted() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        // Недостижимая в работе порча слота (ненулевые зарезервированные биты).
        tx.shared.slots[0].store(1u64 << 40, Ordering::Relaxed);
        assert_eq!(rx.pop(), Pop::Corrupted);
        tx.push(event(1)).unwrap();
        assert_eq!(rx.pop(), Pop::Corrupted);
    }

    #[test]
    fn debug_hides_event_contents() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(7)).unwrap();
        assert_eq!(format!("{:?}", rx.pop()), "Pop::Event(..)");
        assert_eq!(
            format!("{tx:?}"),
            "Producer { capacity: 2, overflowed: false }"
        );
        assert_eq!(
            format!("{rx:?}"),
            "Consumer { capacity: 2, overflowed: false }"
        );
    }

    #[test]
    fn producer_and_consumer_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Producer>();
        assert_send::<Consumer>();
    }

    /// Один producer и один consumer без потерь. Producer не превышает
    /// ёмкость сам (счётчик `consumed` задаёт обратное давление), поэтому
    /// переполнения нет по построению и результат не зависит от скорости потоков.
    #[test]
    fn stress_single_producer_single_consumer_without_overflow() {
        const TOTAL: usize = 300_000;
        const CAPACITY: usize = 64;
        let (mut tx, mut rx) = channel(CAPACITY).unwrap();
        let consumed = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..TOTAL {
                    while i - consumed.load(Ordering::Acquire) >= CAPACITY {
                        std::thread::yield_now();
                    }
                    tx.push(event(i)).expect("переполнение недостижимо");
                }
                assert!(!tx.is_overflowed());
            });
            scope.spawn(|| {
                for i in 0..TOTAL {
                    loop {
                        match rx.pop() {
                            Pop::Event(e) => {
                                assert_eq!(e, event(i), "порядок нарушен на {i}");
                                break;
                            }
                            Pop::Empty => std::thread::yield_now(),
                            other => panic!("неожиданное состояние: {other:?}"),
                        }
                    }
                    consumed.store(i + 1, Ordering::Release);
                }
                assert_eq!(rx.pop(), Pop::Empty);
            });
        });
    }

    /// Один producer и один consumer с обратным давлением по ёмкости
    /// переданной очереди: потерь и переполнения нет по построению.
    fn stress_fifo_with_backpressure(mut tx: Producer, mut rx: Consumer, total: usize) {
        let capacity = tx.capacity();
        let consumed = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..total {
                    while i - consumed.load(Ordering::Acquire) >= capacity {
                        std::thread::yield_now();
                    }
                    tx.push(event(i)).expect("переполнение недостижимо");
                }
                assert!(!tx.is_overflowed());
            });
            scope.spawn(|| {
                for i in 0..total {
                    loop {
                        match rx.pop() {
                            Pop::Event(e) => {
                                assert_eq!(e, event(i), "порядок нарушен на {i}");
                                break;
                            }
                            Pop::Empty => std::thread::yield_now(),
                            other => panic!("неожиданное состояние: {other:?}"),
                        }
                    }
                    consumed.store(i + 1, Ordering::Release);
                }
                assert_eq!(rx.pop(), Pop::Empty);
            });
        });
    }

    #[test]
    fn stress_capacity_one_without_overflow() {
        let (tx, rx) = channel(1).unwrap();
        stress_fifo_with_backpressure(tx, rx, 10_000);
    }

    #[test]
    fn stress_counter_wraparound_without_overflow() {
        let (tx, rx) = channel_at(8, usize::MAX - 5).unwrap();
        stress_fifo_with_backpressure(tx, rx, 10_000);
    }

    /// Producer публикует без ограничения до отказа, consumer читает
    /// параллельно, но после первых `EARLY` событий ждёт окончания producer-а.
    /// Поэтому переполнение гарантировано (опубликовать можно не более
    /// `EARLY + CAPACITY` событий), а результат не зависит от скорости потоков.
    /// Проверяется структура: полученные события — строгий префикс
    /// последовательности без пропусков и повторов, переполнение обнаружено,
    /// терминально, и больше ничего не выдаётся.
    #[test]
    fn stress_overflow_is_terminal_with_concurrent_consumer() {
        const CAPACITY: usize = 8;
        const EARLY: usize = 3;
        for round in 0..300 {
            let (mut tx, mut rx) = channel(CAPACITY).unwrap();
            let producer_done = AtomicBool::new(false);
            let published = AtomicUsize::new(0);

            let received = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut ok = 0;
                    for i in 0..10_000 {
                        if tx.push(event(i)).is_ok() {
                            ok += 1;
                            continue;
                        }
                        // После отказа публикаций больше нет.
                        for j in i..i + 20 {
                            assert_eq!(tx.push(event(j)), Err(Overflowed));
                        }
                        break;
                    }
                    assert!(tx.is_overflowed(), "переполнение гарантировано");
                    published.store(ok, Ordering::Relaxed);
                    producer_done.store(true, Ordering::Release);
                });
                let consumer = scope.spawn(|| {
                    let mut next = 0;
                    loop {
                        if next >= EARLY && !producer_done.load(Ordering::Acquire) {
                            std::thread::yield_now();
                            continue;
                        }
                        match rx.pop() {
                            Pop::Event(e) => {
                                assert_eq!(e, event(next), "раунд {round}");
                                next += 1;
                            }
                            Pop::Empty => std::thread::yield_now(),
                            Pop::Overflowed => break,
                            Pop::Corrupted => panic!("порча слота"),
                        }
                    }
                    for _ in 0..10 {
                        assert_eq!(rx.pop(), Pop::Overflowed);
                    }
                    assert!(rx.is_overflowed());
                    next
                });
                consumer.join().unwrap()
            });

            let published = published.load(Ordering::Relaxed);
            assert!(published <= EARLY + CAPACITY, "раунд {round}");
            assert!(received <= published, "раунд {round}");
        }
    }

    // ---- Producer::mark_lost ----

    #[test]
    fn mark_lost_on_empty_queue_is_terminal_for_consumer() {
        let (mut tx, mut rx) = channel(4).unwrap();
        assert!(!tx.is_overflowed());
        tx.mark_lost();
        assert!(tx.is_overflowed());
        // Не «Empty», а терминальное состояние — и так всегда.
        for _ in 0..5 {
            assert_eq!(rx.pop(), Pop::Overflowed);
        }
        assert!(rx.is_overflowed());
    }

    #[test]
    fn mark_lost_on_partially_filled_queue_stops_consumer_without_draining() {
        let (mut tx, mut rx) = channel(8).unwrap();
        for i in 0..3 {
            tx.push(event(i)).unwrap();
        }
        // Одно событие consumer уже извлёк до потери.
        expect_event(&mut rx, 0);
        tx.mark_lost();
        // Опубликованные, но не извлечённые события не выдаются.
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn mark_lost_on_full_queue_does_not_touch_slots() {
        let (mut tx, mut rx) = channel(4).unwrap();
        for i in 0..4 {
            tx.push(event(i)).unwrap();
        }
        tx.mark_lost();
        assert!(tx.is_overflowed());
        assert_eq!(tx.push(event(99)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
        // Слоты не перезаписаны: содержимое по-прежнему результат pack().
        for i in 0..4 {
            assert_eq!(
                tx.shared.slots[i].load(Ordering::Relaxed),
                event(i).pack(),
                "слот {i}"
            );
        }
    }

    #[test]
    fn mark_lost_is_idempotent() {
        let (mut tx, mut rx) = channel(4).unwrap();
        tx.push(event(0)).unwrap();
        for _ in 0..10 {
            tx.mark_lost();
            assert!(tx.is_overflowed());
        }
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn mark_lost_after_overflow_changes_nothing() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        tx.push(event(1)).unwrap();
        assert_eq!(tx.push(event(2)), Err(Overflowed));
        tx.mark_lost();
        assert_eq!(tx.push(event(3)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn push_after_mark_lost_never_publishes() {
        let (mut tx, mut rx) = channel(8).unwrap();
        tx.mark_lost();
        for i in 0..20 {
            assert_eq!(tx.push(event(i)), Err(Overflowed), "push {i}");
        }
        assert_eq!(rx.pop(), Pop::Overflowed);
        // Ни одно из событий не появилось в слотах и счётчик tail не сдвинулся.
        assert_eq!(tx.shared.tail.load(Ordering::Relaxed), 0);
        assert!(tx
            .shared
            .slots
            .iter()
            .all(|slot| slot.load(Ordering::Relaxed) == 0));
    }

    #[test]
    fn mark_lost_stays_terminal_after_consumer_frees_space() {
        let (mut tx, mut rx) = channel(2).unwrap();
        tx.push(event(0)).unwrap();
        expect_event(&mut rx, 0);
        tx.mark_lost();
        // Место в очереди есть, но терминальность не снимается.
        assert_eq!(tx.push(event(1)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn mark_lost_works_with_capacity_one_and_max_capacity() {
        for capacity in [1, MAX_CAPACITY] {
            let (mut tx, mut rx) = channel(capacity).unwrap();
            tx.mark_lost();
            assert_eq!(tx.push(event(0)), Err(Overflowed));
            assert_eq!(rx.pop(), Pop::Overflowed);
        }
    }

    #[test]
    fn mark_lost_after_counters_wrapped() {
        let (mut tx, mut rx) = channel_at(4, usize::MAX - 1).unwrap();
        for i in 0..3 {
            tx.push(event(i)).unwrap();
            expect_event(&mut rx, i);
        }
        tx.mark_lost();
        assert_eq!(tx.push(event(3)), Err(Overflowed));
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn debug_shows_lost_state_without_event_data() {
        let (mut tx, rx) = channel(4).unwrap();
        tx.push(event(7)).unwrap();
        tx.mark_lost();
        let text = format!("{tx:?} {rx:?}");
        assert!(text.contains("overflowed: true"));
        assert!(!text.contains("vk"));
    }

    #[test]
    fn stress_mark_lost_is_terminal_with_concurrent_consumer() {
        const ROUNDS: usize = 200;
        const PUBLISHED: usize = 40;
        for round in 0..ROUNDS {
            let (mut tx, mut rx) = channel(64).unwrap();
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    for i in 0..PUBLISHED {
                        tx.push(event(i)).unwrap();
                    }
                    tx.mark_lost();
                    assert_eq!(tx.push(event(PUBLISHED)), Err(Overflowed));
                });
                let consumer = scope.spawn(move || {
                    let mut next = 0;
                    loop {
                        match rx.pop() {
                            Pop::Event(e) => {
                                // Полученное — строгий префикс опубликованного.
                                assert_eq!(e, event(next), "раунд {round}");
                                next += 1;
                            }
                            Pop::Empty => std::thread::yield_now(),
                            Pop::Overflowed => break,
                            Pop::Corrupted => panic!("порча слота"),
                        }
                    }
                    for _ in 0..10 {
                        assert_eq!(rx.pop(), Pop::Overflowed);
                    }
                    next
                });
                assert!(consumer.join().unwrap() <= PUBLISHED, "раунд {round}");
            });
        }
    }
}
