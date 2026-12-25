//! Ядро захвата событий: декодирование, классификация, публикация в очередь и
//! агрегированная статистика ([`CaptureCore`]).
//!
//! Чистая логика без Windows. [`CaptureCore`] владеет [`Producer`] очереди и
//! обычными счётчиками `u64`; потоки, атомики, блокировки и выделения памяти
//! компонент не создаёт. Callback Windows hook в `als-win` передаёт `wParam`,
//! `vkCode`, `scanCode` и `flags` в [`CaptureCore::on_event`]; поля `time` и
//! `dwExtraInfo` не передаются и не читаются.
//!
//! # Обработка события
//!
//! 1. Если очередь уже терминальна (переполнение, потеря или внутренняя
//!    потеря), событие не декодируется и не публикуется:
//!    [`CaptureOutcome::AlreadyTerminal`].
//! 2. [`decode_hook_event`]. При [`HookDecision::Lost`] вызывается
//!    [`Producer::mark_lost`], учитывается причина: [`CaptureOutcome::Lost`].
//! 3. Событие классифицируется ([`classify`]) и публикуется. Если очередь
//!    заполнена, фиксируется переполнение: [`CaptureOutcome::Overflowed`];
//!    иначе [`CaptureOutcome::Published`] с классом события.
//!
//! После `Lost` и `Overflowed` обычная публикация невозможна: состояние
//! терминально (sticky), consumer получает `Pop::Overflowed`.
//!
//! Внутренняя потеря ([`CaptureCore::mark_internal_loss`]) переводит очередь в
//! то же sticky-терминальное состояние вне обработки события: она не создаёт
//! событие, не увеличивает `received` и не меняет тождество счётчиков событий.
//!
//! # Классификация
//!
//! Классы взаимно исключающие, применяются по приоритету: `Injected` (любое
//! injected или lower-IL injected событие, так как оно не физическое),
//! `Packet` (`VK_PACKET`), `ProcessKey` (`VK_PROCESSKEY`), `Modifier`
//! (Shift, Ctrl, Alt, Win, CapsLock, включая общие `VK_SHIFT`, `VK_CONTROL`,
//! `VK_MENU`), иначе `Other`. Класс не содержит ни кода клавиши, ни символа.
//!
//! # Статистика и приватность
//!
//! Хранятся только счётчики: сколько событий получено, опубликовано, потеряно
//! (по причинам), сколько раз зафиксировано переполнение, сколько событий
//! пришло после терминального состояния, сколько опубликовано по классам и
//! сколько раз очередь была переведена в терминальное состояние внутренней
//! потерей. Коды клавиш, scan codes, флаги, символы и порядок событий не
//! сохраняются и не выводятся. `Debug` у [`CaptureCore`] скрывает содержимое.
//!
//! Тождества: `received = published + lost + overflowed + after_terminal`;
//! сумма `published_by_class` равна `published`; сумма `lost_by_reason`
//! равна `lost`. Внутренняя потеря не является событием и в эти тождества не
//! входит; в одной сессии она фиксируется не более одного раза. Счётчики
//! насыщаются, а не переполняются.

use std::fmt;

use crate::hook_event::{decode_hook_event, HookDecision, LostReason};
use crate::key::{
    VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use crate::queue::{channel, Consumer, Producer, QueueError};
use crate::raw_key::RawKeyEvent;

/// Ёмкость очереди захвата по умолчанию.
pub const DEFAULT_CAPACITY: usize = 1024;

/// `VK_PACKET`: событие `SendInput` с `KEYEVENTF_UNICODE`.
pub const VK_PACKET: u8 = 0xE7;
/// `VK_PROCESSKEY`: клавиша обработана IME.
pub const VK_PROCESSKEY: u8 = 0xE5;

/// Класс события для агрегированной статистики. Данных не содержит.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventClass {
    /// Shift, Ctrl, Alt, Win или CapsLock (не injected).
    Modifier,
    /// Любое injected или lower-IL injected событие.
    Injected,
    /// `VK_PACKET` (не injected).
    Packet,
    /// `VK_PROCESSKEY` (не injected).
    ProcessKey,
    /// Остальные события.
    Other,
}

impl EventClass {
    /// Число классов.
    pub const COUNT: usize = 5;

    /// Все классы в порядке [`EventClass::index`].
    pub const ALL: [EventClass; Self::COUNT] = [
        Self::Modifier,
        Self::Injected,
        Self::Packet,
        Self::ProcessKey,
        Self::Other,
    ];

    /// Стабильный индекс `0..COUNT` (для массивов счётчиков).
    pub const fn index(self) -> usize {
        match self {
            Self::Modifier => 0,
            Self::Injected => 1,
            Self::Packet => 2,
            Self::ProcessKey => 3,
            Self::Other => 4,
        }
    }
}

/// Является ли `vkCode` клавишей-модификатором (включая общие варианты).
fn is_modifier_vk(vk: u8) -> bool {
    matches!(
        usize::from(vk),
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_CAPITAL
    )
}

/// Классифицирует событие. Приоритет и смысл классов — в документации модуля.
pub fn classify(event: &RawKeyEvent) -> EventClass {
    let flags = event.flags();
    if flags.injected || flags.lower_il_injected {
        return EventClass::Injected;
    }
    match event.vk_code() {
        VK_PACKET => EventClass::Packet,
        VK_PROCESSKEY => EventClass::ProcessKey,
        vk if is_modifier_vk(vk) => EventClass::Modifier,
        _ => EventClass::Other,
    }
}

/// Исход обработки одного события [`CaptureCore::on_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOutcome {
    /// Событие опубликовано в очередь.
    Published(EventClass),
    /// Событие недекодируемо: очередь переведена в терминальное состояние.
    Lost(LostReason),
    /// Очередь заполнена: переполнение зафиксировано именно этим событием.
    Overflowed,
    /// Очередь уже терминальна: событие не декодировалось и не публиковалось.
    AlreadyTerminal,
}

/// Агрегированные счётчики. Только числа, без данных о клавишах.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureStats {
    received: u64,
    published: u64,
    lost: u64,
    overflowed: u64,
    after_terminal: u64,
    internal_losses: u64,
    lost_by_reason: [u64; LostReason::COUNT],
    published_by_class: [u64; EventClass::COUNT],
}

impl CaptureStats {
    /// Число вызовов [`CaptureCore::on_event`].
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Число опубликованных событий.
    pub fn published(&self) -> u64 {
        self.published
    }

    /// Число недекодируемых событий (каждое перевело очередь в терминальное
    /// состояние; в одной сессии такое событие максимум одно).
    pub fn lost(&self) -> u64 {
        self.lost
    }

    /// Сколько раз переполнение зафиксировано очередью (в одной сессии
    /// максимум один раз).
    pub fn overflowed(&self) -> u64 {
        self.overflowed
    }

    /// Число событий, пришедших после терминального состояния.
    pub fn after_terminal(&self) -> u64 {
        self.after_terminal
    }

    /// Число внутренних потерь, которыми очередь была переведена в
    /// терминальное состояние ([`CaptureCore::mark_internal_loss`]).
    ///
    /// Внутренняя потеря не является событием и не входит в `received`:
    /// тождество `received = published + lost + overflowed + after_terminal`
    /// сохраняется. В одной сессии счётчик не превышает единицы; повторный
    /// вызов или вызов после уже наступившего терминального состояния ничего
    /// не меняет.
    pub fn internal_losses(&self) -> u64 {
        self.internal_losses
    }

    /// Число потерь по причине.
    pub fn lost_by_reason(&self, reason: LostReason) -> u64 {
        self.lost_by_reason[reason.index()]
    }

    /// Число опубликованных событий класса.
    pub fn published_by_class(&self, class: EventClass) -> u64 {
        self.published_by_class[class.index()]
    }
}

fn bump(counter: &mut u64) {
    *counter = counter.saturating_add(1);
}

/// Ядро захвата: владеет [`Producer`] и счётчиками.
///
/// Не `Clone`; `Debug` скрывает содержимое.
pub struct CaptureCore {
    producer: Producer,
    stats: CaptureStats,
}

impl CaptureCore {
    /// Создаёт ядро над готовым producer-ом.
    pub fn new(producer: Producer) -> Self {
        Self {
            producer,
            stats: CaptureStats::default(),
        }
    }

    /// Создаёт очередь заданной ёмкости и ядро над её producer-ом.
    pub fn with_capacity(capacity: usize) -> Result<(Self, Consumer), QueueError> {
        let (producer, consumer) = channel(capacity)?;
        Ok((Self::new(producer), consumer))
    }

    /// Как [`CaptureCore::with_capacity`] с ёмкостью [`DEFAULT_CAPACITY`].
    pub fn with_default_capacity() -> Result<(Self, Consumer), QueueError> {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Обрабатывает одно событие: декодирует, классифицирует, публикует.
    ///
    /// Не блокирует, не выделяет память, не паникует. Порядок шагов описан в
    /// документации модуля.
    pub fn on_event(
        &mut self,
        w_param: u64,
        vk_code: u32,
        scan_code: u32,
        flags: u32,
    ) -> CaptureOutcome {
        bump(&mut self.stats.received);
        if self.producer.is_overflowed() {
            bump(&mut self.stats.after_terminal);
            return CaptureOutcome::AlreadyTerminal;
        }
        let event = match decode_hook_event(w_param, vk_code, scan_code, flags) {
            HookDecision::Event(event) => event,
            HookDecision::Lost(reason) => {
                self.producer.mark_lost();
                bump(&mut self.stats.lost);
                bump(&mut self.stats.lost_by_reason[reason.index()]);
                return CaptureOutcome::Lost(reason);
            }
        };
        let class = classify(&event);
        match self.producer.push(event) {
            Ok(()) => {
                bump(&mut self.stats.published);
                bump(&mut self.stats.published_by_class[class.index()]);
                CaptureOutcome::Published(class)
            }
            Err(_) => {
                bump(&mut self.stats.overflowed);
                CaptureOutcome::Overflowed
            }
        }
    }

    /// Помечает очередь терминальной из-за внутренней ошибки вне обработки
    /// события (например, сбоя callback-а hook).
    ///
    /// Не создаёт событие и не увеличивает [`CaptureStats::received`].
    /// Переводит producer в sticky-терминальное состояние и увеличивает
    /// [`CaptureStats::internal_losses`] на единицу (с насыщением), только
    /// если очередь ещё не была терминальной. Повторный вызов и вызов после
    /// обычной потери или переполнения ничего не меняет: тождество
    /// `received = published + lost + overflowed + after_terminal` остаётся
    /// прежним.
    pub fn mark_internal_loss(&mut self) {
        if self.producer.is_overflowed() {
            return;
        }
        self.producer.mark_lost();
        bump(&mut self.stats.internal_losses);
    }

    /// Агрегированные счётчики.
    pub fn stats(&self) -> &CaptureStats {
        &self.stats
    }

    /// `true`, если очередь терминальна (переполнение, потеря или внутренняя
    /// потеря).
    pub fn is_terminal(&self) -> bool {
        self.producer.is_overflowed()
    }
}

impl fmt::Debug for CaptureCore {
    /// Содержимое и счётчики скрыты: только признак терминального состояния.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureCore")
            .field("terminal", &self.is_terminal())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook_event::{WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP};
    use crate::queue::{Pop, MAX_CAPACITY};
    use crate::raw_key::{
        KeyTransition, RawKeyFlags, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED,
        LLKHF_LOWER_IL_INJECTED, LLKHF_UP,
    };

    fn raw(vk: u32, flags: u32) -> RawKeyEvent {
        RawKeyEvent::from_hook_fields(vk, 0x1E, flags).unwrap()
    }

    fn assert_identities(stats: &CaptureStats) {
        assert_eq!(
            stats.received(),
            stats.published() + stats.lost() + stats.overflowed() + stats.after_terminal()
        );
        let by_class: u64 = EventClass::ALL
            .iter()
            .map(|&c| stats.published_by_class(c))
            .sum();
        assert_eq!(by_class, stats.published());
        let by_reason: u64 = LostReason::ALL
            .iter()
            .map(|&r| stats.lost_by_reason(r))
            .sum();
        assert_eq!(by_reason, stats.lost());
    }

    // ---- classify ----

    #[test]
    fn modifiers_are_classified() {
        for vk in [
            0x10u32, 0xA0, 0xA1, 0x11, 0xA2, 0xA3, 0x12, 0xA4, 0xA5, 0x5B, 0x5C, 0x14,
        ] {
            assert_eq!(classify(&raw(vk, 0)), EventClass::Modifier, "vk {vk:#x}");
            assert_eq!(
                classify(&raw(vk, LLKHF_UP)),
                EventClass::Modifier,
                "vk {vk:#x} up"
            );
        }
    }

    #[test]
    fn packet_and_processkey_are_classified() {
        assert_eq!(classify(&raw(0xE7, 0)), EventClass::Packet);
        assert_eq!(classify(&raw(0xE5, 0)), EventClass::ProcessKey);
        assert_eq!(classify(&raw(0xE7, LLKHF_UP)), EventClass::Packet);
        assert_eq!(classify(&raw(0xE5, LLKHF_UP)), EventClass::ProcessKey);
    }

    #[test]
    fn injected_has_priority_over_every_other_class() {
        for vk in [0xA0u32, 0xE7, 0xE5, 0x41] {
            assert_eq!(
                classify(&raw(vk, LLKHF_INJECTED)),
                EventClass::Injected,
                "vk {vk:#x}"
            );
            assert_eq!(
                classify(&raw(vk, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED)),
                EventClass::Injected
            );
        }
    }

    #[test]
    fn ordinary_keys_are_other() {
        for vk in [0x41u32, 0x20, 0x0D, 0x70, 0x5D, 0x90, 0x01, 0xFE] {
            assert_eq!(classify(&raw(vk, 0)), EventClass::Other, "vk {vk:#x}");
        }
        // extended / alt-down сами по себе класс не меняют.
        assert_eq!(
            classify(&raw(0x41, LLKHF_EXTENDED | LLKHF_ALTDOWN)),
            EventClass::Other
        );
    }

    #[test]
    fn classify_is_total_over_all_valid_vk_codes() {
        for vk in 1..=254u8 {
            for injected in [false, true] {
                let flags = RawKeyFlags {
                    extended: false,
                    injected,
                    lower_il_injected: false,
                    alt_down: false,
                };
                let e = RawKeyEvent::new(vk, 0, KeyTransition::Down, flags).unwrap();
                let class = classify(&e);
                assert_eq!(class == EventClass::Injected, injected);
            }
        }
    }

    #[test]
    fn class_indices_are_dense_and_stable() {
        assert_eq!(EventClass::ALL.len(), EventClass::COUNT);
        for (i, class) in EventClass::ALL.iter().enumerate() {
            assert_eq!(class.index(), i);
        }
    }

    // ---- CaptureCore ----

    #[test]
    fn default_capacity_is_1024_and_queue_maximum_is_unchanged() {
        assert_eq!(DEFAULT_CAPACITY, 1024);
        assert_eq!(MAX_CAPACITY, 65536);
        let (_core, mut rx) = CaptureCore::with_default_capacity().unwrap();
        assert_eq!(rx.capacity(), 1024);
        assert_eq!(rx.pop(), Pop::Empty);
        assert!(CaptureCore::with_capacity(0).is_err());
        assert!(CaptureCore::with_capacity(3).is_err());
        assert!(CaptureCore::with_capacity(MAX_CAPACITY * 2).is_err());
    }

    #[test]
    fn valid_events_are_published_in_order_and_counted_by_class() {
        let (mut core, mut rx) = CaptureCore::with_capacity(16).unwrap();
        let input: [(u64, u32, u32); 7] = [
            (WM_KEYDOWN, 0x41, 0),                // other
            (WM_KEYUP, 0x41, LLKHF_UP),           // other
            (WM_SYSKEYDOWN, 0xA4, LLKHF_ALTDOWN), // modifier
            (WM_SYSKEYUP, 0xA4, LLKHF_UP),        // modifier
            (WM_KEYDOWN, 0xE7, 0),                // packet
            (WM_KEYDOWN, 0xE5, 0),                // processkey
            (WM_KEYDOWN, 0x42, LLKHF_INJECTED),   // injected
        ];
        let expected = [
            EventClass::Other,
            EventClass::Other,
            EventClass::Modifier,
            EventClass::Modifier,
            EventClass::Packet,
            EventClass::ProcessKey,
            EventClass::Injected,
        ];
        for (&(w, vk, flags), class) in input.iter().zip(expected) {
            assert_eq!(
                core.on_event(w, vk, 0x1E, flags),
                CaptureOutcome::Published(class)
            );
        }
        for &(w, vk, flags) in &input {
            let want = match decode_hook_event(w, vk, 0x1E, flags) {
                HookDecision::Event(e) => e,
                HookDecision::Lost(_) => panic!("тестовое событие недопустимо"),
            };
            assert_eq!(rx.pop(), Pop::Event(want));
        }
        assert_eq!(rx.pop(), Pop::Empty);

        let s = core.stats();
        assert_eq!(s.received(), 7);
        assert_eq!(s.published(), 7);
        assert_eq!(s.lost(), 0);
        assert_eq!(s.overflowed(), 0);
        assert_eq!(s.after_terminal(), 0);
        assert_eq!(s.published_by_class(EventClass::Other), 2);
        assert_eq!(s.published_by_class(EventClass::Modifier), 2);
        assert_eq!(s.published_by_class(EventClass::Packet), 1);
        assert_eq!(s.published_by_class(EventClass::ProcessKey), 1);
        assert_eq!(s.published_by_class(EventClass::Injected), 1);
        assert!(!core.is_terminal());
        assert_identities(s);
    }

    #[test]
    fn lost_marks_queue_terminal_and_counts_reason() {
        let (mut core, mut rx) = CaptureCore::with_capacity(8).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        // Неизвестный wParam — Lost.
        assert_eq!(
            core.on_event(0x0102, 0x41, 0x1E, 0),
            CaptureOutcome::Lost(LostReason::UnknownMessage)
        );
        assert!(core.is_terminal());
        // Consumer не получает ни опубликованное ранее, ни последующее.
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);

        let s = core.stats();
        assert_eq!(s.received(), 2);
        assert_eq!(s.published(), 1);
        assert_eq!(s.lost(), 1);
        assert_eq!(s.lost_by_reason(LostReason::UnknownMessage), 1);
        assert_eq!(s.overflowed(), 0);
        assert_identities(s);
    }

    #[test]
    fn every_lost_reason_is_counted_separately() {
        let cases = [
            (
                0x1234u64,
                0x41u32,
                0x1Eu32,
                0u32,
                LostReason::UnknownMessage,
            ),
            (
                WM_KEYDOWN,
                0x41,
                0x1E,
                LLKHF_UP,
                LostReason::DirectionMismatch,
            ),
            (WM_KEYDOWN, 0, 0x1E, 0, LostReason::InvalidVkCode),
            (WM_KEYDOWN, 0x41, 0x100, 0, LostReason::InvalidScanCode),
            (WM_KEYDOWN, 0x41, 0x1E, 0x04, LostReason::InvalidFlags),
        ];
        for (w, vk, scan, flags, reason) in cases {
            let (mut core, mut rx) = CaptureCore::with_capacity(4).unwrap();
            assert_eq!(
                core.on_event(w, vk, scan, flags),
                CaptureOutcome::Lost(reason)
            );
            assert_eq!(rx.pop(), Pop::Overflowed);
            for other in LostReason::ALL {
                let want = u64::from(other == reason);
                assert_eq!(core.stats().lost_by_reason(other), want);
            }
            assert_identities(core.stats());
        }
    }

    #[test]
    fn lost_on_first_event_makes_empty_queue_terminal() {
        let (mut core, mut rx) = CaptureCore::with_capacity(4).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0xFF, 0, 0),
            CaptureOutcome::Lost(LostReason::InvalidVkCode)
        );
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn nothing_is_published_after_lost() {
        let (mut core, mut rx) = CaptureCore::with_capacity(8).unwrap();
        let _ = core.on_event(WM_KEYDOWN, 0, 0, 0);
        for _ in 0..20 {
            assert_eq!(
                core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
                CaptureOutcome::AlreadyTerminal
            );
        }
        assert_eq!(rx.pop(), Pop::Overflowed);

        let s = core.stats();
        assert_eq!(s.received(), 21);
        assert_eq!(s.published(), 0);
        assert_eq!(s.lost(), 1);
        assert_eq!(s.after_terminal(), 20);
        assert_identities(s);
    }

    #[test]
    fn repeated_invalid_events_after_lost_are_not_counted_as_new_losses() {
        let (mut core, _rx) = CaptureCore::with_capacity(8).unwrap();
        let _ = core.on_event(0x1, 0x41, 0x1E, 0);
        for _ in 0..5 {
            assert_eq!(core.on_event(0x1, 0, 0, 0), CaptureOutcome::AlreadyTerminal);
        }
        assert_eq!(core.stats().lost(), 1);
        assert_eq!(core.stats().after_terminal(), 5);
        assert_identities(core.stats());
    }

    #[test]
    fn overflow_is_recorded_and_stops_publication() {
        let (mut core, mut rx) = CaptureCore::with_capacity(2).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x42, 0x30, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x43, 0x2E, 0),
            CaptureOutcome::Overflowed
        );
        assert!(core.is_terminal());
        // Дальше публикации нет, даже если consumer освободит место.
        assert_eq!(rx.pop(), Pop::Overflowed);
        for _ in 0..5 {
            assert_eq!(
                core.on_event(WM_KEYDOWN, 0x44, 0x20, 0),
                CaptureOutcome::AlreadyTerminal
            );
        }

        let s = core.stats();
        assert_eq!(s.received(), 8);
        assert_eq!(s.published(), 2);
        assert_eq!(s.overflowed(), 1);
        assert_eq!(s.lost(), 0);
        assert_eq!(s.after_terminal(), 5);
        assert_eq!(s.published_by_class(EventClass::Other), 2);
        assert_identities(s);
    }

    #[test]
    fn overflow_after_consumer_drained_still_blocks_publication() {
        let (mut core, mut rx) = CaptureCore::with_capacity(1).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x42, 0x30, 0),
            CaptureOutcome::Overflowed
        );
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x43, 0x2E, 0),
            CaptureOutcome::AlreadyTerminal
        );
        assert_identities(core.stats());
    }

    #[test]
    fn overflowed_event_is_not_counted_in_published_class() {
        let (mut core, _rx) = CaptureCore::with_capacity(1).unwrap();
        let _ = core.on_event(WM_KEYDOWN, 0xA0, 0x2A, 0);
        let _ = core.on_event(WM_KEYDOWN, 0xE7, 0x1E, 0);
        let s = core.stats();
        assert_eq!(s.published_by_class(EventClass::Modifier), 1);
        assert_eq!(s.published_by_class(EventClass::Packet), 0);
        assert_eq!(s.overflowed(), 1);
        assert_identities(s);
    }

    #[test]
    fn mixed_scenario_keeps_identities() {
        let (mut core, mut rx) = CaptureCore::with_capacity(4).unwrap();
        let script: [(u64, u32, u32, u32); 9] = [
            (WM_KEYDOWN, 0x41, 0x1E, 0),
            (WM_KEYUP, 0x41, 0x1E, LLKHF_UP),
            (WM_KEYDOWN, 0xA0, 0x2A, 0),
            (WM_KEYDOWN, 0xE7, 0x1E, 0),
            (WM_KEYDOWN, 0x42, 0x30, 0), // переполнение
            (WM_KEYDOWN, 0, 0, 0),       // после терминального: не декодируется
            (0xDEAD, 0, 0, 0),
            (WM_KEYDOWN, 0x41, 0x1E, 0),
            (WM_KEYUP, 0x41, 0x1E, LLKHF_UP),
        ];
        for (w, vk, scan, flags) in script {
            let _ = core.on_event(w, vk, scan, flags);
            assert_identities(core.stats());
        }
        let s = core.stats();
        assert_eq!(s.received(), 9);
        assert_eq!(s.published(), 4);
        assert_eq!(s.overflowed(), 1);
        assert_eq!(s.lost(), 0);
        assert_eq!(s.after_terminal(), 4);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn on_event_is_total_for_arbitrary_input() {
        let (mut core, _rx) = CaptureCore::with_capacity(8).unwrap();
        for w in [0u64, WM_KEYDOWN, WM_KEYUP, u64::MAX] {
            for vk in [0u32, 1, 0xE7, 0x100, u32::MAX] {
                for scan in [0u32, 0xFF, 0x100, u32::MAX] {
                    for flags in [0u32, LLKHF_UP, 0xFF, u32::MAX] {
                        let _ = core.on_event(w, vk, scan, flags);
                    }
                }
            }
        }
        assert_identities(core.stats());
    }

    #[test]
    fn new_wraps_an_existing_producer() {
        let (producer, mut rx) = channel(4).unwrap();
        let mut core = CaptureCore::new(producer);
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        assert!(matches!(rx.pop(), Pop::Event(_)));
    }

    #[test]
    fn producer_already_terminal_is_respected() {
        let (mut producer, mut rx) = channel(4).unwrap();
        producer.mark_lost();
        let mut core = CaptureCore::new(producer);
        assert!(core.is_terminal());
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::AlreadyTerminal
        );
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_identities(core.stats());
    }

    #[test]
    fn debug_hides_all_content() {
        let (mut core, _rx) = CaptureCore::with_capacity(4).unwrap();
        let _ = core.on_event(WM_KEYDOWN, 0x41, 0x1E, LLKHF_INJECTED);
        assert_eq!(format!("{core:?}"), "CaptureCore { terminal: false, .. }");
        let _ = core.on_event(0x1, 0, 0, 0);
        assert_eq!(format!("{core:?}"), "CaptureCore { terminal: true, .. }");
    }

    #[test]
    fn mark_internal_loss_makes_queue_terminal_without_fabricating_event() {
        let (mut core, mut rx) = CaptureCore::with_capacity(8).unwrap();
        core.mark_internal_loss();

        assert!(core.is_terminal());
        assert_eq!(format!("{core:?}"), "CaptureCore { terminal: true, .. }");
        let s = core.stats();
        assert_eq!(s.received(), 0);
        assert_eq!(s.published(), 0);
        assert_eq!(s.lost(), 0);
        assert_eq!(s.overflowed(), 0);
        assert_eq!(s.after_terminal(), 0);
        assert_eq!(s.internal_losses(), 1);
        for class in EventClass::ALL {
            assert_eq!(s.published_by_class(class), 0);
        }
        for reason in LostReason::ALL {
            assert_eq!(s.lost_by_reason(reason), 0);
        }
        assert_identities(s);
        assert_eq!(rx.pop(), Pop::Overflowed);
        assert_eq!(rx.pop(), Pop::Overflowed);
    }

    #[test]
    fn mark_internal_loss_is_idempotent_and_events_after_it_count_as_after_terminal() {
        const CAPACITY: usize = 4;
        for occupancy in 0..=CAPACITY {
            let (mut core, mut rx) = CaptureCore::with_capacity(CAPACITY).unwrap();
            for i in 0..occupancy {
                let vk = 1 + i as u32;
                assert_eq!(
                    core.on_event(WM_KEYDOWN, vk, 0x1E, 0),
                    CaptureOutcome::Published(EventClass::Other)
                );
            }

            core.mark_internal_loss();
            assert!(core.is_terminal());
            for _ in 0..3 {
                // Событие после терминального состояния не декодируется и не
                // увеличивает lost, даже если его поля некорректны.
                assert_eq!(
                    core.on_event(WM_KEYDOWN, 0, 0, 0),
                    CaptureOutcome::AlreadyTerminal
                );
            }
            core.mark_internal_loss();

            let s = core.stats();
            assert_eq!(s.received(), occupancy as u64 + 3);
            assert_eq!(s.published(), occupancy as u64);
            assert_eq!(s.lost(), 0);
            assert_eq!(s.overflowed(), 0);
            assert_eq!(s.after_terminal(), 3);
            assert_eq!(s.internal_losses(), 1);
            assert_eq!(s.published_by_class(EventClass::Other), occupancy as u64);
            assert_identities(s);
            assert_eq!(rx.pop(), Pop::Overflowed);
        }
    }

    #[test]
    fn mark_internal_loss_after_existing_terminal_state_does_not_add_loss() {
        let (mut core, _rx) = CaptureCore::with_capacity(4).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0, 0, 0),
            CaptureOutcome::Lost(LostReason::InvalidVkCode)
        );
        core.mark_internal_loss();
        let s = core.stats();
        assert_eq!(s.received(), 1);
        assert_eq!(s.lost(), 1);
        assert_eq!(s.internal_losses(), 0);
        assert_identities(s);

        let (mut core, _rx) = CaptureCore::with_capacity(1).unwrap();
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x41, 0x1E, 0),
            CaptureOutcome::Published(EventClass::Other)
        );
        assert_eq!(
            core.on_event(WM_KEYDOWN, 0x42, 0x1E, 0),
            CaptureOutcome::Overflowed
        );
        core.mark_internal_loss();
        let s = core.stats();
        assert_eq!(s.received(), 2);
        assert_eq!(s.published(), 1);
        assert_eq!(s.overflowed(), 1);
        assert_eq!(s.internal_losses(), 0);
        assert_identities(s);
    }

    #[test]
    fn internal_losses_counter_saturates() {
        let (mut core, _rx) = CaptureCore::with_capacity(2).unwrap();
        core.stats.internal_losses = u64::MAX;
        core.mark_internal_loss();
        assert!(core.is_terminal());
        assert_eq!(core.stats().internal_losses(), u64::MAX);
        assert_eq!(core.stats().received(), 0);
        assert_identities(core.stats());

        core.mark_internal_loss();
        assert_eq!(core.stats().internal_losses(), u64::MAX);
    }
}
