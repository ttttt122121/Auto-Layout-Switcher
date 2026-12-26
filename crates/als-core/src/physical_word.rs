//! Ограниченный буфер физических клавиш текущего слова (D2.6a).
//!
//! Модуль не знает о Windows и не преобразует клавиши в символы или буквы:
//! вызывающий код сам сообщает категорию каждой физической клавиши. Здесь
//! только накопление идентичностей клавиш (scan code, `extended`, снимок
//! модификаторов) для последующего независимого от модификаторов разбора
//! раскладок. Никакого универсального отображения scan code/VK в букву нет.
//!
//! # Категории клавиш
//!
//! * [`PhysicalKeyClass::CandidateLetter`] — кандидат в букву слова;
//!   идентичность клавиши добавляется в текущее слово.
//! * [`PhysicalKeyClass::WordBoundary`] — граница слова: накопленная
//!   последовательность возвращается, буфер очищается и снова готов к сбору.
//! * [`PhysicalKeyClass::Excluded`] — исключённая клавиша: текущее слово
//!   теряет достоверность, очищается и игнорируется до следующей границы или
//!   [`PhysicalWordEvent::Reset`].
//!
//! Классификацию выполняет вызывающий код (worker/core-side, не callback
//! hook): `als-core` не решает, является ли конкретная клавиша буквой.
//!
//! # Клавиши и повторы
//!
//! Учитывается только нажатие (`KeyDown`); `KeyUp` лишь снимает признак
//! удерживаемой клавиши и никогда ничего не добавляет. Повторное нажатие уже
//! удерживаемой физической клавиши (autorepeat) игнорируется и не дублирует
//! букву. Идентичность для удержания — `scan_code` + `extended`; снимок
//! модификаторов в него не входит и сохраняется в записи слова.
//!
//! # Ограничение размера и отказы
//!
//! Размер фиксирован: не более [`MAX_PHYSICAL_WORD_KEYS`] записей, без
//! выделения памяти и без роста. При переполнении накопленная часть
//! отбрасывается, буфер помечается переполненным и игнорирует кандидатов до
//! границы слова или [`PhysicalWordEvent::Reset`]. Малое (`scan_code == 0`,
//! непредставимое в [`KeyStroke`]) событие и конфликт категорий у повторного
//! нажатия считаются некорректными и также инвалидируют слово. Частичное
//! слово никогда не возвращается.
//!
//! [`PhysicalWordEvent::Invalidate`] — явная потеря достоверности текущего
//! слова: очистка, игнорирование кандидатов до границы слова или `Reset`.
//! [`PhysicalWordEvent::Reset`] — известная новая граница: очистка и
//! немедленный возврат к сбору (в том числе из отбрасывания/переполнения).
//!
//! # Приватность
//!
//! История слов не хранится, текст и символы не создаются, временных меток
//! нет. `Debug` буфера, события, идентичности и готовой последовательности не
//! раскрывает scan code, `extended` и модификаторы (только длину и состояния).

use std::fmt;

use crate::input::MAX_WORD_CHARS;
use crate::key::{KeyStroke, Modifiers, ScanCode};

/// Максимальное число физических клавиш в одном слове.
pub const MAX_PHYSICAL_WORD_KEYS: usize = MAX_WORD_CHARS;

/// Число возможных идентичностей удерживаемой клавиши: `scan_code` (8 бит) и
/// признак `extended` (1 бит).
const HELD_SLOTS: usize = 512;

/// Категория физической клавиши, назначаемая вызывающим кодом.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalKeyClass {
    /// Кандидат в букву слова: идентичность может быть добавлена.
    CandidateLetter,
    /// Граница слова: завершить текущее слово и начать новое.
    WordBoundary,
    /// Исключённая клавиша: инвалидировать текущее слово.
    Excluded,
}

/// Идентичность физической клавиши для буфера слова.
///
/// Хранит только то, что нужно будущему преобразователю раскладок:
/// `scan_code` (включая допустимый ноль как признак непригодной записи),
/// `extended` и снимок [`Modifiers`]. Виртуальная клавиша сюда не входит:
/// она зависит от раскладки и не является физической идентичностью.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhysicalKeyId {
    scan_code: u8,
    extended: bool,
    modifiers: Modifiers,
}

impl PhysicalKeyId {
    /// Создаёт идентичность. Нулевой `scan_code` допускается только для того,
    /// чтобы [`PhysicalWord`] мог явно распознать непригодное событие и
    /// инвалидировать слово; [`PhysicalKeyId::key_stroke`] для него даёт `None`.
    pub fn new(scan_code: u8, extended: bool, modifiers: Modifiers) -> Self {
        Self {
            scan_code,
            extended,
            modifiers,
        }
    }

    /// Scan code (`0..=255`); ноль означает непригодную клавишу.
    pub fn scan_code(&self) -> u8 {
        self.scan_code
    }

    /// Признак расширенной клавиши (`extended`).
    pub fn extended(&self) -> bool {
        self.extended
    }

    /// Снимок модификаторов на момент нажатия.
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// `true`, если идентичность можно представить как [`KeyStroke`].
    pub fn is_usable(&self) -> bool {
        self.scan_code != 0
    }

    /// [`KeyStroke`] для будущего преобразования; `None` при нулевом scan code.
    pub fn key_stroke(&self) -> Option<KeyStroke> {
        let scan_code = ScanCode::new(self.scan_code)?;
        Some(KeyStroke::new(scan_code, self.extended, self.modifiers))
    }
}

impl From<crate::stream::PhysicalKey> for PhysicalKeyId {
    fn from(key: crate::stream::PhysicalKey) -> Self {
        Self::new(key.scan_code(), key.extended(), key.modifiers())
    }
}

impl fmt::Debug for PhysicalKeyId {
    /// Scan code, `extended` и модификаторы скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PhysicalKeyId(..)")
    }
}

/// Событие буфера физического слова.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PhysicalWordEvent {
    /// Нажатие клавиши с категорией, назначенной вызывающим кодом.
    KeyDown {
        key: PhysicalKeyId,
        class: PhysicalKeyClass,
    },
    /// Отпускание клавиши: только снимает признак удержания.
    KeyUp { key: PhysicalKeyId },
    /// Известная граница нового независимого ввода: очистка и сразу сбор.
    Reset,
    /// Явная потеря достоверности текущего слова.
    Invalidate,
}

impl fmt::Debug for PhysicalWordEvent {
    /// Содержимое идентичности скрыто.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyDown { class, .. } => write!(f, "KeyDown({class:?}, ..)"),
            Self::KeyUp { .. } => f.write_str("KeyUp(..)"),
            Self::Reset => f.write_str("Reset"),
            Self::Invalidate => f.write_str("Invalidate"),
        }
    }
}

/// Готовая физическая последовательность слова.
///
/// Не выделяет память: копия ограниченного буфера фиксированного размера.
/// Содержит идентичности в порядке ввода; вызывающий код может независимо
/// преобразовать одну и ту же последовательность в нескольких раскладках.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhysicalSequence {
    keys: [Option<KeyStroke>; MAX_PHYSICAL_WORD_KEYS],
    len: usize,
}

impl PhysicalSequence {
    /// Число клавиш в слове.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true`, если клавиш нет (такая последовательность не создаётся).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Клавиша по индексу в порядке ввода.
    pub fn get(&self, index: usize) -> Option<KeyStroke> {
        if index < self.len {
            self.keys[index]
        } else {
            None
        }
    }

    /// Итератор по клавишам в порядке ввода (без выделения памяти).
    pub fn iter(&self) -> impl Iterator<Item = KeyStroke> + '_ {
        self.keys[..self.len].iter().flatten().copied()
    }
}

impl fmt::Debug for PhysicalSequence {
    /// Содержимое последовательности скрыто: только длина.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhysicalSequence")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Collecting,
    Discarding,
    Overflowed,
}

/// Ограниченный буфер физических клавиш текущего слова.
pub struct PhysicalWord {
    keys: [Option<KeyStroke>; MAX_PHYSICAL_WORD_KEYS],
    len: usize,
    state: State,
    /// Категория удерживаемой клавиши для подавления autorepeat.
    held: [Option<PhysicalKeyClass>; HELD_SLOTS],
}

impl PhysicalWord {
    /// Создаёт пустой буфер в режиме сбора.
    pub fn new() -> Self {
        Self {
            keys: [None; MAX_PHYSICAL_WORD_KEYS],
            len: 0,
            state: State::Collecting,
            held: [None; HELD_SLOTS],
        }
    }

    /// Применяет событие. Готовая последовательность возвращается только на
    /// границе слова ([`PhysicalKeyClass::WordBoundary`]) и только если слово
    /// не пусто и не потеряно.
    pub fn handle(&mut self, event: PhysicalWordEvent) -> Option<PhysicalSequence> {
        match event {
            PhysicalWordEvent::KeyDown { key, class } => self.key_down(key, class),
            PhysicalWordEvent::KeyUp { key } => {
                self.held[held_slot(&key)] = None;
                None
            }
            PhysicalWordEvent::Reset => {
                self.reset_all();
                None
            }
            PhysicalWordEvent::Invalidate => {
                self.invalidate();
                None
            }
        }
    }

    /// Число накопленных клавиш.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true`, если накопленных клавиш нет.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true`, если текущее слово потеряно из-за переполнения.
    pub fn is_overflowed(&self) -> bool {
        self.state == State::Overflowed
    }

    /// `true`, если буфер отбрасывает ввод до границы слова или сброса
    /// (включая переполнение).
    pub fn is_discarding(&self) -> bool {
        self.state != State::Collecting
    }

    fn key_down(
        &mut self,
        key: PhysicalKeyId,
        class: PhysicalKeyClass,
    ) -> Option<PhysicalSequence> {
        let slot = held_slot(&key);
        if let Some(previous_class) = self.held[slot] {
            if previous_class != class {
                // Повторная клавиша с другой категорией — нарушение протокола.
                self.invalidate();
            }
            return None;
        }
        self.held[slot] = Some(class);

        let Some(stroke) = key.key_stroke() else {
            // Непригодный scan code: слово теряет достоверность.
            self.invalidate();
            return None;
        };

        match class {
            PhysicalKeyClass::CandidateLetter => {
                self.push(stroke);
                None
            }
            PhysicalKeyClass::WordBoundary => self.finish_word(),
            PhysicalKeyClass::Excluded => {
                self.invalidate();
                None
            }
        }
    }

    fn push(&mut self, stroke: KeyStroke) {
        if self.state != State::Collecting {
            return;
        }
        if self.len == MAX_PHYSICAL_WORD_KEYS {
            self.wipe_keys();
            self.state = State::Overflowed;
            return;
        }
        self.keys[self.len] = Some(stroke);
        self.len += 1;
    }

    fn finish_word(&mut self) -> Option<PhysicalSequence> {
        let sequence = if self.state == State::Collecting && self.len != 0 {
            Some(PhysicalSequence {
                keys: self.keys,
                len: self.len,
            })
        } else {
            None
        };
        self.wipe_keys();
        self.state = State::Collecting;
        sequence
    }

    fn invalidate(&mut self) {
        self.wipe_keys();
        self.held.fill(None);
        if self.state == State::Collecting {
            self.state = State::Discarding;
        }
    }

    fn reset_all(&mut self) {
        self.wipe_keys();
        self.held.fill(None);
        self.state = State::Collecting;
    }

    fn wipe_keys(&mut self) {
        self.keys = [None; MAX_PHYSICAL_WORD_KEYS];
        self.len = 0;
    }
}

fn held_slot(key: &PhysicalKeyId) -> usize {
    usize::from(key.scan_code) | (usize::from(key.extended) << 8)
}

impl Default for PhysicalWord {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for PhysicalWord {
    /// Содержимое, scan code, `extended` и модификаторы скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhysicalWord")
            .field("len", &self.len)
            .field("overflowed", &self.is_overflowed())
            .field("discarding", &self.is_discarding())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(scan: u8) -> PhysicalKeyId {
        PhysicalKeyId::new(scan, false, Modifiers::default())
    }

    fn down(scan: u8) -> PhysicalWordEvent {
        PhysicalWordEvent::KeyDown {
            key: key(scan),
            class: PhysicalKeyClass::CandidateLetter,
        }
    }

    fn down_class(scan: u8, class: PhysicalKeyClass) -> PhysicalWordEvent {
        PhysicalWordEvent::KeyDown {
            key: key(scan),
            class,
        }
    }

    fn up(scan: u8) -> PhysicalWordEvent {
        PhysicalWordEvent::KeyUp { key: key(scan) }
    }

    fn press(buffer: &mut PhysicalWord, scan: u8) {
        assert!(buffer.handle(down(scan)).is_none());
        assert!(buffer.handle(up(scan)).is_none());
    }

    fn release(buffer: &mut PhysicalWord, scan: u8) {
        assert!(buffer.handle(up(scan)).is_none());
    }

    fn boundary(buffer: &mut PhysicalWord) -> Option<PhysicalSequence> {
        let sequence = buffer.handle(down_class(0x39, PhysicalKeyClass::WordBoundary));
        assert!(buffer.handle(up(0x39)).is_none());
        sequence
    }

    #[test]
    fn new_buffer_is_empty_and_collecting() {
        let buffer = PhysicalWord::new();
        assert!(buffer.is_empty());
        assert_eq!(buffer.len(), 0);
        assert!(!buffer.is_overflowed());
        assert!(!buffer.is_discarding());
        assert_eq!(PhysicalWord::default().len(), 0);
    }

    #[test]
    fn accumulates_key_identities_and_returns_them_on_boundary() {
        let mut buffer = PhysicalWord::new();
        let modifiers = Modifiers {
            left_shift: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        let shifted = PhysicalKeyId::new(0x10, false, modifiers);
        assert!(buffer
            .handle(PhysicalWordEvent::KeyDown {
                key: shifted,
                class: PhysicalKeyClass::CandidateLetter,
            })
            .is_none());
        press(&mut buffer, 0x11);
        assert_eq!(buffer.len(), 2);

        let sequence = boundary(&mut buffer).expect("непустое слово");
        assert_eq!(sequence.len(), 2);
        assert!(!sequence.is_empty());
        assert_eq!(sequence.get(0), shifted.key_stroke());
        assert_eq!(sequence.get(1), key(0x11).key_stroke());
        assert_eq!(sequence.get(2), None);
        let mut iter = sequence.iter();
        assert_eq!(iter.next(), shifted.key_stroke());
        assert_eq!(iter.next(), key(0x11).key_stroke());
        assert_eq!(iter.next(), None);
        assert_eq!(sequence.get(0).unwrap().modifiers, modifiers);
        assert_eq!(sequence.get(0).unwrap().scan_code.value(), 0x10);
        assert_eq!(sequence.get(1).unwrap().scan_code.value(), 0x11);
        assert!(buffer.is_empty());
        assert!(!buffer.is_discarding());
    }

    #[test]
    fn boundary_key_is_not_accumulated_and_empty_boundary_returns_none() {
        let mut buffer = PhysicalWord::new();
        assert_eq!(boundary(&mut buffer), None);
        press(&mut buffer, 0x10);
        assert_eq!(buffer.len(), 1);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn several_words_are_kept_without_history() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        release(&mut buffer, 0x10);
        let first = boundary(&mut buffer).unwrap();
        press(&mut buffer, 0x11);
        release(&mut buffer, 0x11);
        let second = boundary(&mut buffer).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first.get(0).unwrap().scan_code.value(), 0x10);
        assert_eq!(second.get(0).unwrap().scan_code.value(), 0x11);
        assert!(buffer.is_empty());
    }

    #[test]
    fn key_up_never_adds_and_allows_next_press() {
        let mut buffer = PhysicalWord::new();
        buffer.handle(PhysicalWordEvent::KeyUp { key: key(0x10) });
        assert!(buffer.is_empty());
        press(&mut buffer, 0x10);
        release(&mut buffer, 0x10);
        press(&mut buffer, 0x10);
        assert_eq!(buffer.len(), 2);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 2);
    }

    #[test]
    fn repeated_key_down_does_not_duplicate_letter() {
        let mut buffer = PhysicalWord::new();
        for _ in 0..5 {
            assert!(buffer.handle(down(0x10)).is_none());
        }
        assert_eq!(buffer.len(), 1);
        assert!(buffer.handle(down(0x11)).is_none());
        assert!(buffer.handle(down(0x11)).is_none());
        assert_eq!(buffer.len(), 2);
        let sequence = boundary(&mut buffer).unwrap();
        assert_eq!(sequence.len(), 2);
        assert_eq!(sequence.get(0).unwrap().scan_code.value(), 0x10);
        assert_eq!(sequence.get(1).unwrap().scan_code.value(), 0x11);
    }

    #[test]
    fn same_scan_with_different_extended_is_a_different_key() {
        let mut buffer = PhysicalWord::new();
        let plain = PhysicalKeyId::new(0x1C, false, Modifiers::default());
        let extended = PhysicalKeyId::new(0x1C, true, Modifiers::default());
        assert!(buffer
            .handle(PhysicalWordEvent::KeyDown {
                key: plain,
                class: PhysicalKeyClass::CandidateLetter,
            })
            .is_none());
        assert!(buffer
            .handle(PhysicalWordEvent::KeyDown {
                key: extended,
                class: PhysicalKeyClass::CandidateLetter,
            })
            .is_none());
        assert_eq!(buffer.len(), 2);
        let sequence = boundary(&mut buffer).unwrap();
        assert!(!sequence.get(0).unwrap().extended);
        assert!(sequence.get(1).unwrap().extended);
    }

    #[test]
    fn key_up_of_one_modifier_variant_releases_only_its_slot() {
        let mut buffer = PhysicalWord::new();
        let plain = PhysicalKeyId::new(0x10, false, Modifiers::default());
        let extended = PhysicalKeyId::new(0x10, true, Modifiers::default());
        buffer.handle(PhysicalWordEvent::KeyDown {
            key: plain,
            class: PhysicalKeyClass::CandidateLetter,
        });
        buffer.handle(PhysicalWordEvent::KeyDown {
            key: extended,
            class: PhysicalKeyClass::CandidateLetter,
        });
        buffer.handle(PhysicalWordEvent::KeyUp { key: plain });
        buffer.handle(PhysicalWordEvent::KeyDown {
            key: plain,
            class: PhysicalKeyClass::CandidateLetter,
        });
        assert_eq!(boundary(&mut buffer).unwrap().len(), 3);
    }

    #[test]
    fn excluded_key_invalidates_candidate_until_boundary() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        press(&mut buffer, 0x11);
        assert!(buffer
            .handle(down_class(0x2A, PhysicalKeyClass::Excluded))
            .is_none());
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());

        press(&mut buffer, 0x12);
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_discarding());
        press(&mut buffer, 0x13);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn excluded_key_does_not_emit_itself() {
        let mut buffer = PhysicalWord::new();
        buffer.handle(down_class(0x2A, PhysicalKeyClass::Excluded));
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn explicit_invalidate_clears_and_discards_until_boundary() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        assert!(buffer.handle(PhysicalWordEvent::Invalidate).is_none());
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        assert!(buffer.handle(PhysicalWordEvent::Invalidate).is_none());
        press(&mut buffer, 0x11);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        press(&mut buffer, 0x12);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn reset_clears_without_output_and_resumes_immediately() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        buffer.handle(PhysicalWordEvent::Invalidate);
        buffer.handle(PhysicalWordEvent::Reset);
        assert!(buffer.is_empty());
        assert!(!buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        press(&mut buffer, 0x11);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn reset_clears_held_state() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        buffer.handle(PhysicalWordEvent::Reset);
        press(&mut buffer, 0x10);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn boundary_recovers_from_invalidated_candidate_without_returning_it() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        buffer.handle(PhysicalWordEvent::Invalidate);
        assert_eq!(boundary(&mut buffer), None);
        press(&mut buffer, 0x11);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn exactly_maximum_length_is_accepted() {
        let mut buffer = PhysicalWord::new();
        for i in 0..MAX_PHYSICAL_WORD_KEYS {
            press(&mut buffer, i as u8 + 1);
        }
        assert_eq!(buffer.len(), MAX_PHYSICAL_WORD_KEYS);
        assert!(!buffer.is_overflowed());
        let sequence = boundary(&mut buffer).unwrap();
        assert_eq!(sequence.len(), MAX_PHYSICAL_WORD_KEYS);
        assert_eq!(
            sequence
                .get(MAX_PHYSICAL_WORD_KEYS - 1)
                .unwrap()
                .scan_code
                .value(),
            MAX_PHYSICAL_WORD_KEYS as u8
        );
    }

    #[test]
    fn overflow_drops_word_and_rejects_partial_tail() {
        let mut buffer = PhysicalWord::new();
        for i in 0..MAX_PHYSICAL_WORD_KEYS {
            press(&mut buffer, i as u8 + 1);
        }
        assert!(buffer
            .handle(down((MAX_PHYSICAL_WORD_KEYS + 1) as u8))
            .is_none());
        assert!(buffer.is_overflowed());
        assert!(buffer.is_discarding());
        assert!(buffer.is_empty());
        press(&mut buffer, 0x60);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
        assert!(!buffer.is_discarding());
        press(&mut buffer, 0x61);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn reset_recovers_from_overflow_immediately() {
        let mut buffer = PhysicalWord::new();
        for i in 0..=MAX_PHYSICAL_WORD_KEYS {
            press(&mut buffer, (i % 200) as u8 + 1);
        }
        assert!(buffer.is_overflowed());
        buffer.handle(PhysicalWordEvent::Reset);
        assert!(!buffer.is_overflowed());
        assert!(!buffer.is_discarding());
        press(&mut buffer, 0x10);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn malformed_zero_scan_code_invalidates_instead_of_accumulating() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        let bad = PhysicalKeyId::new(0, false, Modifiers::default());
        assert!(!bad.is_usable());
        assert_eq!(bad.key_stroke(), None);
        assert!(buffer
            .handle(PhysicalWordEvent::KeyDown {
                key: bad,
                class: PhysicalKeyClass::CandidateLetter,
            })
            .is_none());
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        press(&mut buffer, 0x11);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn malformed_zero_scan_boundary_does_not_finish_word() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        let bad = PhysicalKeyId::new(0, false, Modifiers::default());
        assert!(buffer
            .handle(PhysicalWordEvent::KeyDown {
                key: bad,
                class: PhysicalKeyClass::WordBoundary,
            })
            .is_none());
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
    }

    #[test]
    fn repeated_key_with_conflicting_class_invalidates() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        press(&mut buffer, 0x11);
        assert!(buffer
            .handle(down_class(0x10, PhysicalKeyClass::Excluded))
            .is_none());
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
    }

    #[test]
    fn boundary_and_excluded_repeats_do_not_duplicate_effects() {
        let mut buffer = PhysicalWord::new();
        press(&mut buffer, 0x10);
        // Повтор границы той же удерживаемой клавишей не выдаёт слово ещё раз.
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
        assert_eq!(boundary(&mut buffer), None);
        release(&mut buffer, 0x39);
        press(&mut buffer, 0x11);
        assert_eq!(boundary(&mut buffer).unwrap().len(), 1);
    }

    #[test]
    fn debug_hides_key_identities_and_modifiers() {
        let modifiers = Modifiers {
            left_shift: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        let key_id = PhysicalKeyId::new(0x2A, true, modifiers);
        let event = PhysicalWordEvent::KeyDown {
            key: key_id,
            class: PhysicalKeyClass::CandidateLetter,
        };
        let mut buffer = PhysicalWord::new();
        buffer.handle(event);
        let sequence = boundary(&mut buffer).unwrap();
        for rendered in [
            format!("{key_id:?}"),
            format!("{event:?}"),
            format!("{sequence:?}"),
            format!("{buffer:?}"),
        ] {
            assert!(!rendered.contains("left_shift"));
            assert!(!rendered.contains("caps_lock"));
            assert!(!rendered.contains("2a"));
            assert!(!rendered.contains("2A"));
            assert!(!rendered.contains("0x2a"));
            assert!(!rendered.contains("0x2A"));
        }
        assert_eq!(format!("{key_id:?}"), "PhysicalKeyId(..)");
        assert_eq!(format!("{event:?}"), "KeyDown(CandidateLetter, ..)");
        assert_eq!(format!("{:?}", PhysicalKeyClass::Excluded), "Excluded");
        assert_eq!(format!("{:?}", PhysicalWordEvent::Reset), "Reset");
    }
}
