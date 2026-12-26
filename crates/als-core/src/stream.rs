//! Автомат обработки очереди событий: [`Consumer`] → [`StreamProcessor`] →
//! [`Step`].
//!
//! Чистая логика без Windows API, потоков, таймеров, Unicode-преобразования и
//! пользовательских callback. [`StreamProcessor`] извлекает [`Pop`] из очереди
//! ограниченным [`StreamProcessor::poll`] и обновляет [`ModifierTracker`]:
//!
//! * [`Step::Physical`] — допустимое физическое нажатие не-модификатора в
//!   состоянии [`ModifierState::Known`] без удерживаемых Ctrl, Alt или Win;
//! * [`Step::Invalidate`] — текущее слово нужно считать недостоверным
//!   (например, переход `Known → Uncertain`, injected-событие,
//!   `VK_PACKET`, `VK_PROCESSKEY` или блокирующий модификатор);
//! * [`Step::Terminal`] — очередь сообщила [`Pop::Overflowed`] или
//!   [`Pop::Corrupted`]; автомат переходит в поглощающее терминальное
//!   состояние.
//!
//! # Модификаторы
//!
//! Начальное состояние tracker-а — [`ModifierState::Uncertain`]. Восстановить
//! `Known` может только явно переданный доверенный снимок
//! ([`StreamProcessor::provide_snapshot`]); обычные события этого не делают.
//! Shift и CapsLock не блокируют [`Step::Physical`] сами по себе, AltGr не
//! угадывается: любое удерживаемое состояние Ctrl, Alt или Win блокирует
//! физическое событие. Key-up обновляет tracker, но никогда не даёт
//! [`Step::Physical`].
//!
//! # Политики
//!
//! [`StreamPolicy::StrictKnown`] — политика по умолчанию, описанная выше:
//! [`Step::Physical`] выдаётся только при достоверном состоянии модификаторов
//! и не при удерживаемых Ctrl, Alt или Win; семантика D2.5.3a сохранена.
//!
//! [`StreamPolicy::DenyOnly`] — отдельная явно выбираемая best-effort
//! политика для упрощённого разбора без требования глобального `Known`.
//! [`Step::Physical`] выдаётся и при [`ModifierState::Uncertain`], пока не
//! наблюдается запрет. Наблюдённое нажатие Ctrl, Alt или Win (включая
//! стороны и общие VK) запрещает выдачу и инвалидирует текущее слово;
//! соответствующее отпускание снимает запрет. Shift и CapsLock обычные буквы
//! не запрещают. Injected-события, `VK_PACKET`, `VK_PROCESSKEY`, общие
//! модификаторы и неверный `extended` переводят DenyOnly в fail-closed
//! состояние до явного [`StreamProcessor::provide_snapshot`]; очередь
//! `Overflowed`/`Corrupted` остаётся поглощающим терминальным состоянием.
//!
//! # Ограничение DenyOnly
//!
//! DenyOnly не может обнаружить модификатор, уже удерживаемый до установки
//! hook, если его key-down не наблюдался. Это лишь best-effort фильтр, а не
//! доказательство отпускания модификаторов; он допустим только потому, что
//! этот этап не изменяет текст и не внедряет ввод. `GetAsyncKeyState` и
//! Windows API не используются. `Debug` физических клавиш и счётчиков не
//! раскрывает коды, scan codes, флаги и снимок модификаторов.
//!
//! # Неопределённость и Invalidate
//!
//! Каждый эпизод неопределённости (включая начальный `Uncertain`) выдаёт не
//! более одного [`Step::Invalidate`]. Переход `Known → Uncertain` даёт
//! `Invalidate` с конкретной причиной; последующие события в том же эпизоде
//! поглощаются без повторной лавины. Новый доверенный снимок завершает эпизод
//! и возвращает `Known`. `VK_PACKET` и `VK_PROCESSKEY` считаются потерей
//! достоверности и переводят tracker в `Uncertain`. Нажатия при удерживаемом
//! Ctrl, Alt, Win или `LLKHF_ALTDOWN` дают одно `Invalidate` на непрерывный
//! эпизод блокировки и никогда не дают [`Step::Physical`].
//!
//! # Терминальное состояние
//!
//! [`Pop::Overflowed`] и [`Pop::Corrupted`] переводят процессор в
//! поглощающее терминальное состояние: [`StreamProcessor::poll`] больше не
//! извлекает события, не обрабатывает их и не выдаёт [`Step::Physical`].
//! [`StreamProcessor::provide_snapshot`] после терминального состояния
//! игнорируется. Если терминальное состояние возникло посреди `poll`,
//! результаты относятся только к событиям до него, а шаг
//! [`Step::Terminal`] завершает выдачу.
//!
//! # Приватность
//!
//! [`StreamProcessor`] не хранит текст, последовательности клавиш и историю
//! событий. `Debug` [`PhysicalKey`], [`Step`] и [`StreamProcessor`] не
//! раскрывает коды клавиш, scan codes, флаги и снимок модификаторов.
//! [`WorkerCounters`] содержит только агрегированные числа.

use std::fmt;

use crate::capture::{VK_PACKET, VK_PROCESSKEY};
use crate::key::{
    KeyStroke, Modifiers, ScanCode, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use crate::modifier::{ModifierState, ModifierTracker, TrustedSnapshot};
use crate::queue::{Consumer, Pop};
use crate::raw_key::RawKeyEvent;

/// Политика выдачи физических клавиш [`StreamProcessor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPolicy {
    /// Строгая политика D2.5.3a (по умолчанию): требуется `Known` и нет
    /// удерживаемых Ctrl, Alt или Win.
    StrictKnown,
    /// Best-effort политика D2.6a: физические клавиши выдаются и в
    /// `Uncertain`, пока наблюдается запрет Ctrl/Alt/Win или fail-closed
    /// состояние. Не является доказательством отпускания модификаторов.
    DenyOnly,
}

/// Допустимое физическое нажатие клавиши в состоянии `Known`.
///
/// Содержит снимок модификаторов на момент события. `Debug` скрывает все
/// значения.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhysicalKey {
    vk_code: u8,
    scan_code: u8,
    extended: bool,
    modifiers: Modifiers,
}

impl PhysicalKey {
    /// Виртуальная клавиша (`1..=254`).
    pub fn vk_code(&self) -> u8 {
        self.vk_code
    }

    /// Scan code (`0..=255`).
    pub fn scan_code(&self) -> u8 {
        self.scan_code
    }

    /// Признак расширенной клавиши (`LLKHF_EXTENDED`).
    pub fn extended(&self) -> bool {
        self.extended
    }

    /// Снимок модификаторов на момент нажатия.
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// [`KeyStroke`] для последующего преобразования, если `scanCode` ненулевой.
    ///
    /// [`ScanCode`] не допускает ноль; для такого события возвращается `None`,
    /// без подмены и угадывания.
    pub fn key_stroke(&self) -> Option<KeyStroke> {
        let scan_code = ScanCode::new(self.scan_code)?;
        Some(KeyStroke::new(scan_code, self.extended, self.modifiers))
    }
}

impl fmt::Debug for PhysicalKey {
    /// Код клавиши, scan code, признак extended и модификаторы скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PhysicalKey(..)")
    }
}

/// Причина [`Step::Invalidate`]. Данных события не содержит.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidateReason {
    /// Событие пришло в уже неопределённом состоянии (включая начальное).
    ModifiersUncertain,
    /// Встретилось injected-событие (`INJECTED` или `LOWER_IL_INJECTED`).
    Injected,
    /// Общий `VK_SHIFT`, `VK_CONTROL` или `VK_MENU` неоднозначен.
    AmbiguousModifier,
    /// У отслеживаемого модификатора неожиданный признак `extended`.
    ExtendedMismatch,
    /// Отпускание модификатора, который tracker считал отпущенным.
    UnexpectedRelease,
    /// Иная потеря согласованности модификаторов.
    InconsistentModifiers,
    /// `VK_PACKET` (например, Unicode-ввод).
    Packet,
    /// `VK_PROCESSKEY` (клавиша обработана IME).
    ProcessKey,
    /// Нажатие при удерживаемом Ctrl, Alt, Win или `LLKHF_ALTDOWN`.
    ShortcutModifier,
}

/// Причина поглощающего терминального состояния.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalCause {
    /// Очередь сообщила переполнение или потерю (`Pop::Overflowed`).
    Overflowed,
    /// Очередь сообщила повреждённый слот (`Pop::Corrupted`).
    Corrupted,
}

/// Результат обработки очереди.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Допустимое физическое нажатие.
    Physical(PhysicalKey),
    /// Текущее слово нужно инвалидировать.
    Invalidate(InvalidateReason),
    /// Очередь терминальна; дальнейшие события не обрабатываются.
    Terminal(TerminalCause),
}

impl fmt::Debug for Step {
    /// Содержимое [`PhysicalKey`] скрыто.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Physical(_) => f.write_str("Step::Physical(..)"),
            Self::Invalidate(reason) => write!(f, "Step::Invalidate({reason:?})"),
            Self::Terminal(cause) => write!(f, "Step::Terminal({cause:?})"),
        }
    }
}

/// Агрегированные счётчики работы [`StreamProcessor`]. Только числа.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerCounters {
    polls: u64,
    pops: u64,
    events: u64,
    physical_keys: u64,
    invalidates: u64,
    terminal_steps: u64,
}

impl WorkerCounters {
    /// Число вызовов [`StreamProcessor::poll`] (включая вызовы после
    /// терминального состояния и с нулевым бюджетом).
    pub fn polls(&self) -> u64 {
        self.polls
    }

    /// Число вызовов [`Consumer::pop`], включая `Pop::Empty` и терминальные.
    pub fn pops(&self) -> u64 {
        self.pops
    }

    /// Число обработанных `Pop::Event`.
    pub fn events(&self) -> u64 {
        self.events
    }

    /// Число выданных [`Step::Physical`].
    pub fn physical_keys(&self) -> u64 {
        self.physical_keys
    }

    /// Число выданных [`Step::Invalidate`].
    pub fn invalidates(&self) -> u64 {
        self.invalidates
    }

    /// Число выданных [`Step::Terminal`] (не более одного).
    pub fn terminal_steps(&self) -> u64 {
        self.terminal_steps
    }
}

fn bump(counter: &mut u64) {
    *counter = counter.saturating_add(1);
}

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

fn modifiers_block_physical(modifiers: &Modifiers, alt_down: bool) -> bool {
    modifiers.left_ctrl
        || modifiers.right_ctrl
        || modifiers.left_alt
        || modifiers.right_alt
        || modifiers.left_win
        || modifiers.right_win
        || alt_down
}

/// Причина потери согласованности после [`ModifierTracker::apply`].
fn tracker_uncertain_reason(event: &RawKeyEvent) -> InvalidateReason {
    let flags = event.flags();
    if flags.injected || flags.lower_il_injected {
        return InvalidateReason::Injected;
    }
    let vk = usize::from(event.vk_code());
    if matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU) {
        return InvalidateReason::AmbiguousModifier;
    }
    let expected_extended = match vk {
        VK_LSHIFT | VK_RSHIFT | VK_LCONTROL | VK_LMENU | VK_CAPITAL => Some(false),
        VK_RCONTROL | VK_RMENU | VK_LWIN | VK_RWIN => Some(true),
        _ => None,
    };
    match expected_extended {
        Some(expected) if flags.extended != expected => InvalidateReason::ExtendedMismatch,
        Some(_) => InvalidateReason::UnexpectedRelease,
        None => InvalidateReason::InconsistentModifiers,
    }
}

/// Причина fail-closed состояния DenyOnly для события; `None` — событие
/// можно обрабатывать best-effort.
fn deny_poison_reason(event: &RawKeyEvent) -> Option<InvalidateReason> {
    let flags = event.flags();
    if flags.injected || flags.lower_il_injected {
        return Some(InvalidateReason::Injected);
    }
    match event.vk_code() {
        VK_PACKET => return Some(InvalidateReason::Packet),
        VK_PROCESSKEY => return Some(InvalidateReason::ProcessKey),
        _ => {}
    }
    let vk = usize::from(event.vk_code());
    if matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU) {
        return Some(InvalidateReason::AmbiguousModifier);
    }
    let expected_extended = match vk {
        VK_LSHIFT | VK_RSHIFT | VK_LCONTROL | VK_LMENU | VK_CAPITAL => Some(false),
        VK_RCONTROL | VK_RMENU | VK_LWIN | VK_RWIN => Some(true),
        _ => None,
    };
    if matches!(expected_extended, Some(expected) if flags.extended != expected) {
        return Some(InvalidateReason::ExtendedMismatch);
    }
    None
}

/// Обновляет best-effort наблюдаемые модификаторы DenyOnly.
fn update_deny_modifiers(modifiers: &mut Modifiers, caps_key_held: &mut bool, event: &RawKeyEvent) {
    let down = !event.is_key_up();
    match usize::from(event.vk_code()) {
        VK_LSHIFT => modifiers.left_shift = down,
        VK_RSHIFT => modifiers.right_shift = down,
        VK_LCONTROL => modifiers.left_ctrl = down,
        VK_RCONTROL => modifiers.right_ctrl = down,
        VK_LMENU => modifiers.left_alt = down,
        VK_RMENU => modifiers.right_alt = down,
        VK_LWIN => modifiers.left_win = down,
        VK_RWIN => modifiers.right_win = down,
        VK_CAPITAL => {
            if down {
                if !*caps_key_held {
                    modifiers.caps_lock = !modifiers.caps_lock;
                    *caps_key_held = true;
                }
            } else {
                *caps_key_held = false;
            }
        }
        _ => {}
    }
}

/// Автомат обработки событий из очереди.
///
/// Не `Clone`; `Debug` не раскрывает коды клавиш и модификаторы.
pub struct StreamProcessor {
    policy: StreamPolicy,
    tracker: ModifierTracker,
    uncertain_notified: bool,
    blocked_notified: bool,
    deny_poisoned: bool,
    deny_modifiers: Modifiers,
    deny_caps_key_held: bool,
    terminal: Option<TerminalCause>,
    counters: WorkerCounters,
}

impl StreamProcessor {
    /// Создаёт автомат со строгой политикой [`StreamPolicy::StrictKnown`] и
    /// начальным состоянием модификаторов `Uncertain`.
    pub fn new() -> Self {
        Self::new_with_policy(StreamPolicy::StrictKnown)
    }

    /// Создаёт автомат с явно выбранной политикой.
    pub fn new_with_policy(policy: StreamPolicy) -> Self {
        Self {
            policy,
            tracker: ModifierTracker::new(),
            uncertain_notified: false,
            blocked_notified: false,
            deny_poisoned: false,
            deny_modifiers: Modifiers::default(),
            deny_caps_key_held: false,
            terminal: None,
            counters: WorkerCounters::default(),
        }
    }

    /// Выбранная политика обработки.
    pub fn policy(&self) -> StreamPolicy {
        self.policy
    }

    /// Передаёт доверенный снимок модификаторов для будущего D2.5.3d.
    ///
    /// В не-терминальном состоянии заменяет состояние tracker-а на `Known` и
    /// завершает текущий эпизод неопределённости. После перехода в
    /// терминальное состояние снимок игнорируется.
    pub fn provide_snapshot(&mut self, snapshot: TrustedSnapshot) {
        if self.terminal.is_some() {
            return;
        }
        self.tracker.set_trusted_snapshot(snapshot);
        self.uncertain_notified = false;
        self.blocked_notified = false;
        self.deny_poisoned = false;
        self.deny_modifiers = snapshot.modifiers;
        self.deny_caps_key_held = snapshot.caps_key_held;
    }

    /// Текущее состояние модификаторов.
    pub fn modifier_state(&self) -> ModifierState {
        self.tracker.state()
    }

    /// Достоверные модификаторы или `None` при `Uncertain`.
    pub fn modifiers(&self) -> Option<Modifiers> {
        self.tracker.modifiers()
    }

    /// `true` после `Pop::Overflowed` или `Pop::Corrupted`.
    pub fn is_terminal(&self) -> bool {
        self.terminal.is_some()
    }

    /// Причина терминального состояния, если оно наступило.
    pub fn terminal_cause(&self) -> Option<TerminalCause> {
        self.terminal
    }

    /// Агрегированные счётчики.
    pub fn counters(&self) -> &WorkerCounters {
        &self.counters
    }

    /// Извлекает из очереди не более `budget` значений [`Consumer::pop`] и
    /// обрабатывает их.
    ///
    /// Бюджет ограничивает число вызовов `pop`, включая `Pop::Empty` и
    /// терминальный `Pop`. При `budget == 0` очередь не опрашивается. Каждое
    /// обработанное событие даёт не более одного [`Step`]; `Pop::Empty`
    /// завершает `poll` без шага. Терминальный `Pop` добавляет
    /// [`Step::Terminal`] и прекращает выдачу. После терминального состояния
    /// вызов сразу возвращает пустой список, не вызывая `pop`.
    pub fn poll(&mut self, consumer: &mut Consumer, budget: usize) -> Vec<Step> {
        self.poll_pop(budget, || consumer.pop())
    }

    fn poll_pop<F>(&mut self, budget: usize, mut next_pop: F) -> Vec<Step>
    where
        F: FnMut() -> Pop,
    {
        bump(&mut self.counters.polls);
        let mut steps = Vec::new();
        if self.terminal.is_some() {
            return steps;
        }
        let mut used = 0;
        while used < budget {
            let pop = next_pop();
            used += 1;
            bump(&mut self.counters.pops);
            let (step, keep_going) = self.handle_pop(pop);
            if let Some(step) = step {
                steps.push(step);
            }
            if !keep_going {
                break;
            }
        }
        steps
    }

    fn handle_pop(&mut self, pop: Pop) -> (Option<Step>, bool) {
        if self.terminal.is_some() {
            return (None, false);
        }
        match pop {
            Pop::Empty => (None, false),
            Pop::Event(event) => {
                bump(&mut self.counters.events);
                (self.process_event(event), true)
            }
            Pop::Overflowed => (Some(self.enter_terminal(TerminalCause::Overflowed)), false),
            Pop::Corrupted => (Some(self.enter_terminal(TerminalCause::Corrupted)), false),
        }
    }

    fn enter_terminal(&mut self, cause: TerminalCause) -> Step {
        self.terminal = Some(cause);
        bump(&mut self.counters.terminal_steps);
        Step::Terminal(cause)
    }

    fn invalidate_step(&mut self, reason: InvalidateReason) -> Step {
        bump(&mut self.counters.invalidates);
        Step::Invalidate(reason)
    }

    fn process_event(&mut self, event: RawKeyEvent) -> Option<Step> {
        match self.policy {
            StreamPolicy::StrictKnown => self.process_event_strict(event),
            StreamPolicy::DenyOnly => self.process_event_deny_only(event),
        }
    }

    fn process_event_strict(&mut self, event: RawKeyEvent) -> Option<Step> {
        let was_known = self.tracker.is_known();
        let state = self.tracker.apply(&event);
        match state {
            ModifierState::Uncertain => {
                self.blocked_notified = false;
                if self.uncertain_notified {
                    return None;
                }
                self.uncertain_notified = true;
                let reason = if was_known {
                    tracker_uncertain_reason(&event)
                } else {
                    InvalidateReason::ModifiersUncertain
                };
                Some(self.invalidate_step(reason))
            }
            ModifierState::Known(modifiers) => {
                self.uncertain_notified = false;
                match event.vk_code() {
                    VK_PACKET => {
                        self.tracker.invalidate();
                        self.uncertain_notified = true;
                        self.blocked_notified = false;
                        return Some(self.invalidate_step(InvalidateReason::Packet));
                    }
                    VK_PROCESSKEY => {
                        self.tracker.invalidate();
                        self.uncertain_notified = true;
                        self.blocked_notified = false;
                        return Some(self.invalidate_step(InvalidateReason::ProcessKey));
                    }
                    _ => {}
                }
                let blocked = modifiers_block_physical(&modifiers, event.flags().alt_down);
                if event.is_key_up() {
                    if !blocked {
                        self.blocked_notified = false;
                    }
                    return None;
                }
                if blocked {
                    if self.blocked_notified {
                        return None;
                    }
                    self.blocked_notified = true;
                    return Some(self.invalidate_step(InvalidateReason::ShortcutModifier));
                }
                self.blocked_notified = false;
                if is_modifier_vk(event.vk_code()) {
                    return None;
                }
                bump(&mut self.counters.physical_keys);
                Some(Step::Physical(PhysicalKey {
                    vk_code: event.vk_code(),
                    scan_code: event.scan_code(),
                    extended: event.flags().extended,
                    modifiers,
                }))
            }
        }
    }

    fn process_event_deny_only(&mut self, event: RawKeyEvent) -> Option<Step> {
        if self.deny_poisoned {
            return None;
        }
        if let Some(reason) = deny_poison_reason(&event) {
            self.deny_poisoned = true;
            self.deny_modifiers = Modifiers::default();
            self.deny_caps_key_held = false;
            self.blocked_notified = false;
            self.uncertain_notified = false;
            self.tracker.invalidate();
            return Some(self.invalidate_step(reason));
        }

        // Tracker остаётся доступным для диагностики, но DenyOnly не гейтит по нему.
        let _ = self.tracker.apply(&event);
        let flags = event.flags();
        update_deny_modifiers(
            &mut self.deny_modifiers,
            &mut self.deny_caps_key_held,
            &event,
        );

        let blocked = modifiers_block_physical(&self.deny_modifiers, flags.alt_down);
        if event.is_key_up() {
            if !blocked {
                self.blocked_notified = false;
            }
            return None;
        }
        if blocked {
            if self.blocked_notified {
                return None;
            }
            self.blocked_notified = true;
            return Some(self.invalidate_step(InvalidateReason::ShortcutModifier));
        }
        self.blocked_notified = false;
        let vk = event.vk_code();
        if is_modifier_vk(vk) {
            return None;
        }
        bump(&mut self.counters.physical_keys);
        Some(Step::Physical(PhysicalKey {
            vk_code: vk,
            scan_code: event.scan_code(),
            extended: flags.extended,
            modifiers: self.deny_modifiers,
        }))
    }
}

impl Default for StreamProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for StreamProcessor {
    /// Значения модификаторов, коды клавиш и счётчики скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamProcessor")
            .field("known", &self.tracker.is_known())
            .field("terminal", &self.terminal.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    use crate::key::{VK_LCONTROL, VK_LMENU, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN};
    use crate::queue::channel;
    use crate::raw_key::{
        RawKeyEvent, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
        LLKHF_UP,
    };

    fn hook(vk: usize, scan: u32, flags: u32) -> RawKeyEvent {
        RawKeyEvent::from_hook_fields(vk as u32, scan, flags).unwrap()
    }

    fn with_flags(vk: u8, flags: u32) -> RawKeyEvent {
        hook(usize::from(vk), 0x1E, flags)
    }

    fn down(vk: u8) -> RawKeyEvent {
        with_flags(vk, 0)
    }

    fn up(vk: u8) -> RawKeyEvent {
        with_flags(vk, LLKHF_UP)
    }

    fn modifier_event(vk: usize, extended: bool, is_up: bool) -> RawKeyEvent {
        let mut flags = if extended { LLKHF_EXTENDED } else { 0 };
        if is_up {
            flags |= LLKHF_UP;
        }
        hook(vk, 0x1D, flags)
    }

    fn snapshot(modifiers: Modifiers) -> TrustedSnapshot {
        TrustedSnapshot {
            modifiers,
            caps_key_held: false,
        }
    }

    fn known() -> StreamProcessor {
        let mut processor = StreamProcessor::new();
        processor.provide_snapshot(snapshot(Modifiers::default()));
        processor
    }

    fn poll_events(processor: &mut StreamProcessor, events: &[RawKeyEvent]) -> Vec<Step> {
        let capacity = events.len().max(1).next_power_of_two();
        let (mut producer, mut consumer) = channel(capacity).unwrap();
        for event in events {
            producer.push(*event).unwrap();
        }
        processor.poll(&mut consumer, events.len() + 1)
    }

    fn physical(steps: &[Step]) -> Vec<(u8, u8, bool, Modifiers)> {
        steps
            .iter()
            .filter_map(|step| match step {
                Step::Physical(key) => Some((
                    key.vk_code(),
                    key.scan_code(),
                    key.extended(),
                    key.modifiers(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn initial_state_is_uncertain_and_counters_are_zero() {
        let processor = StreamProcessor::new();
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
        assert_eq!(processor.modifiers(), None);
        assert!(!processor.is_terminal());
        assert_eq!(processor.terminal_cause(), None);
        let counters = processor.counters();
        assert_eq!(*counters, WorkerCounters::default());
        assert_eq!(counters.polls(), 0);
        assert_eq!(counters.pops(), 0);
        assert_eq!(counters.events(), 0);
        assert_eq!(counters.physical_keys(), 0);
        assert_eq!(counters.invalidates(), 0);
        assert_eq!(counters.terminal_steps(), 0);
    }

    #[test]
    fn initial_uncertainty_emits_single_invalidate_and_no_physical() {
        let mut processor = StreamProcessor::new();
        let events = [down(0x41), down(0x42), up(0x41), down(0x43)];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(
            steps,
            vec![Step::Invalidate(InvalidateReason::ModifiersUncertain)]
        );
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
        assert!(physical(&steps).is_empty());
        let counters = processor.counters();
        assert_eq!(counters.polls(), 1);
        assert_eq!(counters.pops(), 5);
        assert_eq!(counters.events(), 4);
        assert_eq!(counters.physical_keys(), 0);
        assert_eq!(counters.invalidates(), 1);
        assert_eq!(counters.terminal_steps(), 0);
    }

    #[test]
    fn arbitrary_events_never_restore_known() {
        let mut processor = StreamProcessor::new();
        let first = poll_events(&mut processor, &[down(0x41), up(0x41)]);
        assert_eq!(
            first,
            vec![Step::Invalidate(InvalidateReason::ModifiersUncertain)]
        );
        for _ in 0..3 {
            let steps = poll_events(&mut processor, &[down(0x42), up(0x42)]);
            assert!(steps.is_empty());
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
        }
        let modifiers = Modifiers {
            left_shift: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        processor.provide_snapshot(snapshot(modifiers));
        assert_eq!(processor.modifier_state(), ModifierState::Known(modifiers));
        assert_eq!(processor.modifiers(), Some(modifiers));
    }

    #[test]
    fn valid_key_down_emits_physical_key_with_snapshot_metadata() {
        let mut processor = known();
        let event = hook(0x41, 0x1E, LLKHF_EXTENDED);
        let steps = poll_events(&mut processor, &[event]);
        assert_eq!(steps.len(), 1);
        let Step::Physical(key) = steps[0] else {
            panic!("expected physical key");
        };
        assert_eq!(key.vk_code(), 0x41);
        assert_eq!(key.scan_code(), 0x1E);
        assert!(key.extended());
        assert_eq!(key.modifiers(), Modifiers::default());
        let stroke = key.key_stroke().expect("non-zero scan code");
        assert_eq!(stroke.scan_code.value(), 0x1E);
        assert!(stroke.extended);
        assert_eq!(stroke.modifiers, Modifiers::default());
        assert_eq!(processor.counters().physical_keys(), 1);
        assert_eq!(processor.counters().invalidates(), 0);
    }

    #[test]
    fn key_up_updates_tracker_but_never_emits_physical() {
        let mut processor = known();
        let events = [
            down(0x41),
            up(0x41),
            modifier_event(VK_LSHIFT, false, false),
            down(0x42),
            up(0x42),
            modifier_event(VK_LSHIFT, false, true),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        let keys = physical(&steps);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].0, 0x41);
        assert!(!keys[0].3.left_shift);
        assert_eq!(keys[1].0, 0x42);
        assert!(keys[1].3.left_shift);
        assert_eq!(keys[2].0, 0x43);
        assert!(!keys[2].3.left_shift);
        assert_eq!(steps.len(), 3);
        assert_eq!(
            processor.modifier_state(),
            ModifierState::Known(Modifiers::default())
        );
        assert_eq!(processor.counters().physical_keys(), 3);
    }

    #[test]
    fn shift_and_caps_lock_alone_do_not_block_physical_events() {
        let mut processor = known();
        let events = [
            modifier_event(VK_LSHIFT, false, false),
            down(0x41),
            modifier_event(VK_CAPITAL, false, false),
            down(0x42),
            modifier_event(VK_CAPITAL, false, true),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        let keys = physical(&steps);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].0, 0x41);
        assert!(keys[0].3.left_shift);
        assert!(!keys[0].3.caps_lock);
        assert_eq!(keys[1].0, 0x42);
        assert!(keys[1].3.left_shift);
        assert!(keys[1].3.caps_lock);
        assert_eq!(keys[2].0, 0x43);
        assert!(keys[2].3.left_shift);
        assert!(keys[2].3.caps_lock);
        assert!(steps
            .iter()
            .all(|step| !matches!(step, Step::Invalidate(_))));
    }

    #[test]
    fn right_shift_alone_does_not_block_physical_events() {
        let mut processor = known();
        let events = [
            modifier_event(VK_RSHIFT, false, false),
            down(0x41),
            modifier_event(VK_RSHIFT, false, true),
        ];
        let steps = poll_events(&mut processor, &events);
        let keys = physical(&steps);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, 0x41);
        assert!(keys[0].3.right_shift);
        assert_eq!(steps.len(), 1);
    }

    #[test]
    fn ctrl_alt_and_win_each_block_and_invalidate_once_per_shortcut_episode() {
        let blocking = [
            (VK_LCONTROL, false),
            (VK_RCONTROL, true),
            (VK_LMENU, false),
            (VK_RMENU, true),
            (VK_LWIN, true),
            (VK_RWIN, true),
        ];
        for (vk, extended) in blocking {
            let mut processor = known();
            let events = [
                modifier_event(vk, extended, false),
                modifier_event(vk, extended, false),
                down(0x41),
                down(0x42),
                modifier_event(vk, extended, true),
                down(0x43),
            ];
            let steps = poll_events(&mut processor, &events);
            assert_eq!(
                steps,
                vec![
                    Step::Invalidate(InvalidateReason::ShortcutModifier),
                    Step::Physical(PhysicalKey {
                        vk_code: 0x43,
                        scan_code: 0x1E,
                        extended: false,
                        modifiers: Modifiers::default(),
                    }),
                ],
                "blocking modifier {vk:#x}"
            );
        }
    }

    #[test]
    fn snapshot_with_held_ctrl_alt_or_win_blocks_physical_events() {
        let fields: [fn(&mut Modifiers); 6] = [
            |m| m.left_ctrl = true,
            |m| m.right_ctrl = true,
            |m| m.left_alt = true,
            |m| m.right_alt = true,
            |m| m.left_win = true,
            |m| m.right_win = true,
        ];
        for set_held in fields {
            let mut modifiers = Modifiers::default();
            set_held(&mut modifiers);
            let mut processor = known();
            processor.provide_snapshot(snapshot(modifiers));
            let steps = poll_events(&mut processor, &[down(0x41), down(0x42)]);
            assert_eq!(
                steps,
                vec![Step::Invalidate(InvalidateReason::ShortcutModifier)]
            );
            assert!(physical(&steps).is_empty());
        }
    }

    #[test]
    fn alt_down_flag_blocks_physical_events() {
        let mut processor = known();
        let alt_down = with_flags(0x41, LLKHF_ALTDOWN);
        let steps = poll_events(&mut processor, &[alt_down, down(0x42)]);
        assert_eq!(
            steps,
            vec![
                Step::Invalidate(InvalidateReason::ShortcutModifier),
                Step::Physical(PhysicalKey {
                    vk_code: 0x42,
                    scan_code: 0x1E,
                    extended: false,
                    modifiers: Modifiers::default(),
                }),
            ]
        );
    }

    #[test]
    fn altgr_is_never_inferred() {
        let mut processor = known();
        let events = [
            modifier_event(VK_LCONTROL, false, false),
            modifier_event(VK_RMENU, true, false),
            down(0x41),
        ];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(
            steps,
            vec![Step::Invalidate(InvalidateReason::ShortcutModifier)]
        );
        let modifiers = processor.modifiers().unwrap();
        assert!(modifiers.left_ctrl);
        assert!(modifiers.right_alt);
        assert!(!modifiers.left_alt);
        assert!(!modifiers.right_ctrl);
    }

    #[test]
    fn injected_events_never_produce_physical_and_invalidate_once() {
        for flags in [LLKHF_INJECTED, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED] {
            let mut processor = known();
            let events = [
                with_flags(0x41, flags),
                with_flags(0x41, flags | LLKHF_UP),
                down(0x42),
                modifier_event(VK_LSHIFT, false, false),
            ];
            let steps = poll_events(&mut processor, &events);
            assert_eq!(steps, vec![Step::Invalidate(InvalidateReason::Injected)]);
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
            assert!(physical(&steps).is_empty());
        }
    }

    #[test]
    fn packet_and_process_key_invalidate_and_require_new_snapshot() {
        for (vk, reason) in [
            (VK_PACKET, InvalidateReason::Packet),
            (VK_PROCESSKEY, InvalidateReason::ProcessKey),
        ] {
            let mut processor = known();
            let events = [down(vk), up(vk), down(0x41)];
            let steps = poll_events(&mut processor, &events);
            assert_eq!(steps, vec![Step::Invalidate(reason)]);
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
            assert!(physical(&steps).is_empty());

            processor.provide_snapshot(snapshot(Modifiers::default()));
            let steps = poll_events(&mut processor, &[down(0x47)]);
            assert_eq!(
                physical(&steps),
                vec![(0x47, 0x1E, false, Modifiers::default())]
            );
        }
    }

    #[test]
    fn modifier_inconsistencies_move_to_uncertain_with_one_invalidate() {
        for generic in [VK_SHIFT, VK_CONTROL, VK_MENU] {
            let mut processor = known();
            let bad = hook(generic, 0x2A, 0);
            let steps = poll_events(&mut processor, &[bad, down(0x41), down(0x42)]);
            assert_eq!(
                steps,
                vec![Step::Invalidate(InvalidateReason::AmbiguousModifier)]
            );
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
            assert_eq!(processor.modifiers(), None);
        }

        let cases = [
            (
                hook(VK_RCONTROL, 0x1D, 0),
                InvalidateReason::ExtendedMismatch,
            ),
            (
                modifier_event(VK_LSHIFT, false, true),
                InvalidateReason::UnexpectedRelease,
            ),
        ];
        for (bad, reason) in cases {
            let mut processor = known();
            let steps = poll_events(&mut processor, &[bad, down(0x41)]);
            assert_eq!(steps, vec![Step::Invalidate(reason)]);
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
            assert_eq!(processor.modifiers(), None);
        }
    }

    #[test]
    fn one_invalidate_per_episode_and_snapshot_recovers() {
        let mut processor = known();
        let events = [
            down(0x41),
            hook(VK_RCONTROL, 0x1D, 0),
            down(0x42),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(steps.len(), 2);
        assert_eq!(
            physical(&steps),
            vec![(0x41, 0x1E, false, Modifiers::default())]
        );
        assert_eq!(
            steps[1],
            Step::Invalidate(InvalidateReason::ExtendedMismatch)
        );
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);

        processor.provide_snapshot(snapshot(Modifiers::default()));
        let steps = poll_events(
            &mut processor,
            &[down(0x44), hook(VK_SHIFT, 0x2A, 0), down(0x45)],
        );
        assert_eq!(steps.len(), 2);
        assert_eq!(
            physical(&steps),
            vec![(0x44, 0x1E, false, Modifiers::default())]
        );
        assert_eq!(
            steps[1],
            Step::Invalidate(InvalidateReason::AmbiguousModifier)
        );

        processor.provide_snapshot(snapshot(Modifiers::default()));
        let steps = poll_events(&mut processor, &[down(0x46)]);
        assert_eq!(
            physical(&steps),
            vec![(0x46, 0x1E, false, Modifiers::default())]
        );
        let counters = processor.counters();
        assert_eq!(counters.physical_keys(), 3);
        assert_eq!(counters.invalidates(), 2);
    }

    #[test]
    fn overflowed_pop_enters_absorbing_terminal_state() {
        let (mut producer, mut consumer) = channel(1).unwrap();
        producer.push(down(0x41)).unwrap();
        assert!(producer.push(down(0x42)).is_err());
        let mut processor = known();
        let steps = processor.poll(&mut consumer, 10);
        assert_eq!(steps, vec![Step::Terminal(TerminalCause::Overflowed)]);
        assert!(processor.is_terminal());
        assert_eq!(processor.terminal_cause(), Some(TerminalCause::Overflowed));
        assert_eq!(
            processor.modifier_state(),
            ModifierState::Known(Modifiers::default())
        );

        let before = *processor.counters();
        assert!(processor.poll(&mut consumer, 10).is_empty());
        assert_eq!(processor.counters().polls(), before.polls() + 1);
        assert_eq!(processor.counters().pops(), before.pops());

        let changed = Modifiers {
            left_ctrl: true,
            ..Modifiers::default()
        };
        processor.provide_snapshot(snapshot(changed));
        assert_eq!(
            processor.modifier_state(),
            ModifierState::Known(Modifiers::default())
        );

        let mut calls = 0;
        let steps = processor.poll_pop(5, || {
            calls += 1;
            Pop::Event(down(0x43))
        });
        assert!(steps.is_empty());
        assert_eq!(calls, 0);
        assert_eq!(processor.counters().terminal_steps(), 1);
    }

    #[test]
    fn corrupted_pop_enters_terminal_and_drops_later_events_in_same_poll() {
        let mut processor = known();
        let sequence = [
            Pop::Event(down(0x41)),
            Pop::Corrupted,
            Pop::Event(down(0x42)),
        ];
        let mut index = 0;
        let steps = processor.poll_pop(3, || {
            let pop = sequence[index];
            index += 1;
            pop
        });
        assert_eq!(index, 2);
        assert_eq!(steps.len(), 2);
        assert!(matches!(steps[0], Step::Physical(_)));
        assert_eq!(steps[1], Step::Terminal(TerminalCause::Corrupted));
        assert!(processor.is_terminal());
        assert_eq!(processor.terminal_cause(), Some(TerminalCause::Corrupted));
        assert_eq!(processor.counters().events(), 1);
        assert_eq!(processor.counters().physical_keys(), 1);
        assert_eq!(processor.counters().terminal_steps(), 1);
        assert_eq!(processor.counters().pops(), 2);
    }

    #[test]
    fn overflow_mid_poll_keeps_prior_results_and_drops_events_after_terminal() {
        let mut processor = known();
        let sequence = [
            Pop::Event(down(0x41)),
            Pop::Event(down(0x42)),
            Pop::Overflowed,
            Pop::Event(down(0x43)),
        ];
        let mut index = 0;
        let steps = processor.poll_pop(4, || {
            let pop = sequence[index];
            index += 1;
            pop
        });
        assert_eq!(index, 3);
        assert_eq!(steps.len(), 3);
        assert_eq!(
            physical(&steps[..2]),
            vec![
                (0x41, 0x1E, false, Modifiers::default()),
                (0x42, 0x1E, false, Modifiers::default()),
            ]
        );
        assert_eq!(steps[2], Step::Terminal(TerminalCause::Overflowed));
        assert_eq!(processor.counters().polls(), 1);
        assert_eq!(processor.counters().pops(), 3);
        assert_eq!(processor.counters().events(), 2);
        assert_eq!(processor.counters().physical_keys(), 2);
        assert_eq!(processor.counters().terminal_steps(), 1);

        let steps = processor.poll_pop(4, || {
            index += 1;
            Pop::Event(down(0x44))
        });
        assert!(steps.is_empty());
        assert_eq!(index, 3);
        assert_eq!(processor.counters().polls(), 2);
        assert_eq!(processor.counters().pops(), 3);
        assert_eq!(processor.counters().physical_keys(), 2);
    }

    #[test]
    fn poll_budget_strictly_bounds_queue_extractions() {
        let (mut producer, mut consumer) = channel(8).unwrap();
        for vk in [0x41, 0x42, 0x43, 0x44, 0x45] {
            producer.push(down(vk)).unwrap();
        }
        let mut processor = known();

        let first = processor.poll(&mut consumer, 2);
        assert_eq!(
            physical(&first),
            vec![
                (0x41, 0x1E, false, Modifiers::default()),
                (0x42, 0x1E, false, Modifiers::default()),
            ]
        );
        assert_eq!(processor.counters().polls(), 1);
        assert_eq!(processor.counters().pops(), 2);
        assert_eq!(processor.counters().events(), 2);

        let zero = processor.poll(&mut consumer, 0);
        assert!(zero.is_empty());
        assert_eq!(processor.counters().polls(), 2);
        assert_eq!(processor.counters().pops(), 2);

        let rest = processor.poll(&mut consumer, 10);
        assert_eq!(
            physical(&rest),
            vec![
                (0x43, 0x1E, false, Modifiers::default()),
                (0x44, 0x1E, false, Modifiers::default()),
                (0x45, 0x1E, false, Modifiers::default()),
            ]
        );
        assert_eq!(processor.counters().polls(), 3);
        assert_eq!(processor.counters().pops(), 6);
        assert_eq!(processor.counters().events(), 5);
        assert_eq!(processor.counters().physical_keys(), 5);
    }

    #[test]
    fn worker_counters_match_events_and_steps() {
        let mut processor = known();
        let events = [
            down(0x41),
            up(0x41),
            modifier_event(VK_LCONTROL, false, false),
            down(0x58),
            modifier_event(VK_LCONTROL, false, true),
            with_flags(0x41, LLKHF_INJECTED),
            down(0x42),
            up(0x42),
        ];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(steps.len(), 3);
        assert_eq!(
            physical(&steps),
            vec![(0x41, 0x1E, false, Modifiers::default())]
        );
        assert_eq!(
            steps[1],
            Step::Invalidate(InvalidateReason::ShortcutModifier)
        );
        assert_eq!(steps[2], Step::Invalidate(InvalidateReason::Injected));

        let counters = processor.counters();
        assert_eq!(counters.polls(), 1);
        assert_eq!(counters.pops(), 9);
        assert_eq!(counters.events(), 8);
        assert_eq!(counters.physical_keys(), 1);
        assert_eq!(counters.invalidates(), 2);
        assert_eq!(counters.terminal_steps(), 0);
    }

    #[test]
    fn debug_redacts_key_contents_and_keeps_counters_aggregate() {
        let modifiers = Modifiers {
            left_shift: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        let mut processor = known();
        processor.provide_snapshot(snapshot(modifiers));
        let steps = poll_events(&mut processor, &[down(0x41)]);
        let Step::Physical(key) = steps[0] else {
            panic!("expected physical key");
        };
        let key_debug = format!("{key:?}");
        assert_eq!(key_debug, "PhysicalKey(..)");
        let step_debug = format!("{:?}", Step::Physical(key));
        assert_eq!(step_debug, "Step::Physical(..)");
        assert_eq!(
            format!("{:?}", Step::Invalidate(InvalidateReason::Injected)),
            "Step::Invalidate(Injected)"
        );
        assert_eq!(
            format!("{:?}", Step::Terminal(TerminalCause::Overflowed)),
            "Step::Terminal(Overflowed)"
        );
        let processor_debug = format!("{processor:?}");
        assert!(processor_debug.contains("known: true"));
        assert!(processor_debug.contains("terminal: false"));
        for debug in [&key_debug, &step_debug, &processor_debug] {
            assert!(!debug.contains("left_shift"));
            assert!(!debug.contains("caps_lock"));
            assert!(!debug.contains("0x41"));
            assert!(!debug.contains("65"));
            assert!(!debug.contains("30"));
        }
        let counters_debug = format!("{:?}", processor.counters());
        assert!(counters_debug.contains("physical_keys: 1"));
        assert!(!counters_debug.contains("left_shift"));
        assert!(!counters_debug.contains("0x41"));
    }

    #[test]
    fn deterministic_concurrent_producer_consumer_preserves_order() {
        let (mut producer, mut consumer) = channel(128).unwrap();
        let (start_tx, start_rx) = mpsc::channel();
        let events: Vec<RawKeyEvent> = (0..64)
            .map(|i| {
                let vk = b'A' + (i % 26) as u8;
                let scan = 1 + i as u32;
                hook(usize::from(vk), scan, 0)
            })
            .collect();
        let expected: Vec<(u8, u8)> = events
            .iter()
            .map(|event| (event.vk_code(), event.scan_code()))
            .collect();

        let thread = thread::spawn(move || {
            start_rx.recv().unwrap();
            for event in events {
                producer.push(event).unwrap();
            }
        });

        let mut processor = known();
        start_tx.send(()).unwrap();
        let mut observed = Vec::new();
        loop {
            let steps = processor.poll(&mut consumer, 7);
            for step in steps {
                match step {
                    Step::Physical(key) => {
                        assert!(!key.extended());
                        assert_eq!(key.modifiers(), Modifiers::default());
                        assert!(key.key_stroke().is_some());
                        observed.push((key.vk_code(), key.scan_code()));
                        assert!(observed.len() <= expected.len());
                    }
                    other => panic!("unexpected concurrent step: {other:?}"),
                }
            }
            if observed.len() == expected.len() {
                break;
            }
            thread::yield_now();
        }
        thread.join().unwrap();

        assert_eq!(observed, expected);
        let counters = processor.counters();
        assert!(counters.polls() > 0);
        assert!(counters.pops() >= 64);
        assert_eq!(counters.events(), 64);
        assert_eq!(counters.physical_keys(), 64);
        assert_eq!(counters.invalidates(), 0);
        assert_eq!(counters.terminal_steps(), 0);
    }

    #[test]
    fn key_stroke_rejects_zero_scan_code_without_substitution() {
        let key = PhysicalKey {
            vk_code: 0x41,
            scan_code: 0,
            extended: false,
            modifiers: Modifiers::default(),
        };
        assert_eq!(key.key_stroke(), None);
    }

    fn deny_only() -> StreamProcessor {
        StreamProcessor::new_with_policy(StreamPolicy::DenyOnly)
    }

    #[test]
    fn policy_defaults_to_strict_and_deny_only_is_explicit() {
        assert_eq!(StreamProcessor::new().policy(), StreamPolicy::StrictKnown);
        assert_eq!(
            StreamProcessor::default().policy(),
            StreamPolicy::StrictKnown
        );
        let processor = deny_only();
        assert_eq!(processor.policy(), StreamPolicy::DenyOnly);
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
        assert_eq!(processor.modifiers(), None);
    }

    #[test]
    fn deny_only_emits_physical_keys_while_tracker_is_uncertain() {
        let mut processor = deny_only();
        let events = [down(0x41), down(0x42), up(0x41)];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(
            physical(&steps),
            vec![
                (0x41, 0x1E, false, Modifiers::default()),
                (0x42, 0x1E, false, Modifiers::default()),
            ]
        );
        assert_eq!(steps.len(), 2, "никаких Invalidate в обычном потоке");
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
        assert_eq!(processor.counters().physical_keys(), 2);
        assert_eq!(processor.counters().invalidates(), 0);
        assert_eq!(processor.counters().events(), 3);
    }

    #[test]
    fn deny_only_ctrl_alt_win_down_blocks_until_corresponding_key_up() {
        let blocking = [
            (VK_LCONTROL, false),
            (VK_RCONTROL, true),
            (VK_LMENU, false),
            (VK_RMENU, true),
            (VK_LWIN, true),
            (VK_RWIN, true),
        ];
        for (vk, extended) in blocking {
            let mut processor = deny_only();
            let events = [
                down(0x41),
                modifier_event(vk, extended, false),
                modifier_event(vk, extended, false),
                down(0x58),
                modifier_event(vk, extended, true),
                down(0x42),
            ];
            let steps = poll_events(&mut processor, &events);
            assert_eq!(
                physical(&steps),
                vec![
                    (0x41, 0x1E, false, Modifiers::default()),
                    (0x42, 0x1E, false, Modifiers::default()),
                ],
                "модификатор {vk:#x}"
            );
            assert_eq!(
                steps[1],
                Step::Invalidate(InvalidateReason::ShortcutModifier),
                "модификатор {vk:#x}"
            );
            assert_eq!(steps.len(), 3, "модификатор {vk:#x}");
            assert_eq!(processor.counters().physical_keys(), 2);
            assert_eq!(processor.counters().invalidates(), 1);
        }
    }

    #[test]
    fn deny_only_overlapping_prohibited_modifiers_keep_deny_until_all_released() {
        let mut processor = deny_only();
        let events = [
            modifier_event(VK_LCONTROL, false, false),
            modifier_event(VK_LMENU, false, false),
            down(0x41),
            modifier_event(VK_LCONTROL, false, true),
            down(0x42),
            modifier_event(VK_LMENU, false, true),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(
            steps,
            vec![
                Step::Invalidate(InvalidateReason::ShortcutModifier),
                Step::Physical(PhysicalKey {
                    vk_code: 0x43,
                    scan_code: 0x1E,
                    extended: false,
                    modifiers: Modifiers::default(),
                }),
            ]
        );
    }

    #[test]
    fn deny_only_shift_and_caps_lock_do_not_block_ordinary_letters() {
        let mut processor = deny_only();
        let events = [
            modifier_event(VK_LSHIFT, false, false),
            modifier_event(VK_CAPITAL, false, false),
            down(0x41),
            modifier_event(VK_CAPITAL, false, true),
            down(0x42),
            modifier_event(VK_LSHIFT, false, true),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        let keys = physical(&steps);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].0, 0x41);
        assert!(keys[0].3.left_shift);
        assert!(keys[0].3.caps_lock);
        assert_eq!(keys[1].0, 0x42);
        assert!(keys[1].3.left_shift);
        assert!(keys[1].3.caps_lock);
        assert_eq!(keys[2].0, 0x43);
        assert!(!keys[2].3.left_shift);
        assert!(keys[2].3.caps_lock);
        assert!(steps
            .iter()
            .all(|step| !matches!(step, Step::Invalidate(_) | Step::Terminal(_))));
        assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
    }

    #[test]
    fn deny_only_alt_down_flag_blocks_without_emitting_shortcut_key() {
        let mut processor = deny_only();
        let events = [
            with_flags(0x41, LLKHF_ALTDOWN),
            with_flags(0x42, LLKHF_ALTDOWN),
            down(0x43),
        ];
        let steps = poll_events(&mut processor, &events);
        assert_eq!(
            steps,
            vec![
                Step::Invalidate(InvalidateReason::ShortcutModifier),
                Step::Physical(PhysicalKey {
                    vk_code: 0x43,
                    scan_code: 0x1E,
                    extended: false,
                    modifiers: Modifiers::default(),
                }),
            ]
        );
    }

    #[test]
    fn deny_only_injected_packet_processkey_and_malformed_stay_fail_closed() {
        let cases = [
            (with_flags(0x42, LLKHF_INJECTED), InvalidateReason::Injected),
            (
                with_flags(0x42, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED),
                InvalidateReason::Injected,
            ),
            (down(VK_PACKET), InvalidateReason::Packet),
            (down(VK_PROCESSKEY), InvalidateReason::ProcessKey),
            (
                hook(VK_CONTROL, 0x2A, 0),
                InvalidateReason::AmbiguousModifier,
            ),
            (
                hook(VK_LSHIFT, 0x2A, LLKHF_EXTENDED),
                InvalidateReason::ExtendedMismatch,
            ),
        ];
        for (bad, reason) in cases {
            let mut processor = deny_only();
            let steps = poll_events(&mut processor, &[down(0x41), bad, down(0x42)]);
            assert_eq!(
                steps,
                vec![
                    Step::Physical(PhysicalKey {
                        vk_code: 0x41,
                        scan_code: 0x1E,
                        extended: false,
                        modifiers: Modifiers::default(),
                    }),
                    Step::Invalidate(reason),
                ]
            );
            let absorbed = poll_events(
                &mut processor,
                &[
                    modifier_event(VK_LSHIFT, false, false),
                    modifier_event(VK_LSHIFT, false, true),
                    down(0x43),
                    up(0x43),
                ],
            );
            assert!(absorbed.is_empty(), "{reason:?}");

            processor.provide_snapshot(snapshot(Modifiers::default()));
            let recovered = poll_events(&mut processor, &[down(0x44)]);
            assert_eq!(
                physical(&recovered),
                vec![(0x44, 0x1E, false, Modifiers::default())],
                "{reason:?}"
            );
        }
    }

    #[test]
    fn deny_only_snapshot_seeds_held_prohibited_modifier_state() {
        let mut processor = deny_only();
        let held = Modifiers {
            left_ctrl: true,
            ..Modifiers::default()
        };
        processor.provide_snapshot(snapshot(held));
        let steps = poll_events(
            &mut processor,
            &[
                down(0x41),
                modifier_event(VK_LCONTROL, false, true),
                down(0x42),
            ],
        );
        assert_eq!(
            steps,
            vec![
                Step::Invalidate(InvalidateReason::ShortcutModifier),
                Step::Physical(PhysicalKey {
                    vk_code: 0x42,
                    scan_code: 0x1E,
                    extended: false,
                    modifiers: Modifiers::default(),
                }),
            ]
        );
    }

    #[test]
    fn deny_only_terminal_states_never_revive_by_events_or_snapshot() {
        for (terminal_pop, cause) in [
            (Pop::Overflowed, TerminalCause::Overflowed),
            (Pop::Corrupted, TerminalCause::Corrupted),
        ] {
            let mut processor = deny_only();
            let sequence = [Pop::Event(down(0x41)), terminal_pop, Pop::Event(down(0x42))];
            let mut index = 0;
            let steps = processor.poll_pop(4, || {
                let pop = sequence[index];
                index += 1;
                pop
            });
            assert_eq!(index, 2);
            assert_eq!(steps.len(), 2);
            assert!(matches!(steps[0], Step::Physical(_)));
            assert_eq!(steps[1], Step::Terminal(cause));
            assert!(processor.is_terminal());
            assert_eq!(processor.terminal_cause(), Some(cause));

            processor.provide_snapshot(snapshot(Modifiers::default()));
            assert!(processor.is_terminal());
            assert_eq!(processor.terminal_cause(), Some(cause));
            assert_eq!(processor.modifier_state(), ModifierState::Uncertain);
            assert_eq!(processor.counters().terminal_steps(), 1);

            let mut calls = 0;
            let later = processor.poll_pop(10, || {
                calls += 1;
                Pop::Event(down(0x43))
            });
            assert!(later.is_empty());
            assert_eq!(calls, 0);
        }
    }
}
