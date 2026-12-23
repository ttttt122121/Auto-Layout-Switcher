//! Вызывающий слой блока C3: связывает преобразование одного нажатия в
//! символ с [`KeyedWordBuffer`].
//!
//! Модуль не знает о Windows: результат преобразования (`Result<char, E>`)
//! передаётся извне, поэтому логику можно проверять синтетическими
//! результатами. Реальное преобразование выполняет `als-win`
//! (`translate_keystroke_to_char`), реальные события hook сюда не поступают.
//!
//! # Правила
//!
//! * `Character` + допустимый символ → `Char(c)` вместе с тем же [`KeyStroke`];
//! * `Character` + пробел `' '` (`U+0020`) → `WordBoundary` без [`KeyStroke`];
//!   пробел не попадает ни в текст слова, ни в список клавиш;
//! * `Character` + любая ошибка преобразования → `Invalidate` без
//!   [`KeyStroke`]; ошибка не анализируется и не раскрывается, символ не
//!   подбирается, fallback-преобразований нет;
//! * `Backspace`, `Reset`, `Invalidate` передаются как одноимённые
//!   [`InputEvent`].
//!
//! Единственная автоматическая граница слова — пробел; пунктуация остаётся в
//! слове. Enter, Tab, навигационные и неизвестные клавиши вызывающий код
//! должен передавать как [`TypingEvent::Invalidate`], а не как границу.
//! [`TypingEvent::Reset`] не предназначен для смены фокуса и горячих клавиш.

use crate::input::InputEvent;
use crate::key::KeyStroke;
use crate::keyed::{BufferedWord, KeyedWordBuffer};

/// Событие для вызывающего слоя. `Debug` у [`KeyStroke`] скрывает всё
/// содержимое, поэтому событие безопасно показывать в диагностике.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingEvent {
    /// Обычная символьная клавиша: символ определяется преобразованием.
    Character(KeyStroke),
    /// Удаление последнего символа слова.
    Backspace,
    /// Известная граница, после которой начинается новый независимый ввод.
    Reset,
    /// Потеря достоверности текущего слова.
    Invalidate,
}

/// Применяет результат преобразования одной клавиши к буферу.
///
/// Чистая функция: Windows API не вызывает. Тип ошибки `E` не важен и не
/// читается — любая ошибка инвалидирует слово целиком.
pub fn apply_character_result<E>(
    buffer: &mut KeyedWordBuffer,
    stroke: KeyStroke,
    resolved: Result<char, E>,
) -> Option<BufferedWord> {
    match resolved {
        Ok(' ') => buffer.handle(InputEvent::WordBoundary, None),
        Ok(c) => buffer.handle(InputEvent::Char(c), Some(stroke)),
        Err(_) => buffer.handle(InputEvent::Invalidate, None),
    }
}

/// Ограниченный адаптер: владеет [`KeyedWordBuffer`] и переводит
/// [`TypingEvent`] в события буфера. Истории слов не хранит. `Debug` буфера
/// скрывает содержимое.
#[derive(Debug, Default)]
pub struct TypingAdapter {
    buffer: KeyedWordBuffer,
}

impl TypingAdapter {
    /// Создаёт адаптер с пустым буфером в режиме сбора.
    pub fn new() -> Self {
        Self::default()
    }

    /// Обрабатывает событие. `translate` вызывается только для
    /// [`TypingEvent::Character`] и должен вернуть строго один символ либо
    /// ошибку. Возвращает слово, завершённое этим событием (только пробелом).
    pub fn handle_with<E>(
        &mut self,
        event: TypingEvent,
        translate: impl FnOnce(&KeyStroke) -> Result<char, E>,
    ) -> Option<BufferedWord> {
        match event {
            TypingEvent::Character(stroke) => {
                let resolved = translate(&stroke);
                apply_character_result(&mut self.buffer, stroke, resolved)
            }
            TypingEvent::Backspace => self.buffer.handle(InputEvent::Backspace, None),
            TypingEvent::Reset => self.buffer.handle(InputEvent::Reset, None),
            TypingEvent::Invalidate => self.buffer.handle(InputEvent::Invalidate, None),
        }
    }

    /// Число накопленных символов текущего слова.
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// `true`, если накопленных символов нет.
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// `true`, если буфер игнорирует ввод до границы слова.
    pub fn is_discarding(&self) -> bool {
        self.buffer.is_discarding()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{Modifiers, ScanCode};

    /// Синтетический результат преобразования; тип ошибки произвольный.
    type Synthetic = Result<char, &'static str>;

    fn stroke(code: u8) -> KeyStroke {
        KeyStroke::new(ScanCode::new(code).unwrap(), false, Modifiers::default())
    }

    fn press(adapter: &mut TypingAdapter, code: u8, result: Synthetic) -> Option<BufferedWord> {
        adapter.handle_with(TypingEvent::Character(stroke(code)), |_| result)
    }

    fn type_word(adapter: &mut TypingAdapter, keys: &[(u8, char)]) {
        for &(code, c) in keys {
            assert!(press(adapter, code, Ok(c)).is_none());
        }
    }

    fn word_of(adapter: &mut TypingAdapter) -> Option<BufferedWord> {
        press(adapter, 0x39, Ok(' '))
    }

    #[test]
    fn character_is_added_with_its_keystroke() {
        let mut adapter = TypingAdapter::new();
        assert!(press(&mut adapter, 0x10, Ok('q')).is_none());
        assert_eq!(adapter.len(), 1);
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "q");
        assert_eq!(word.keys, vec![stroke(0x10)]);
    }

    #[test]
    fn space_ends_word_and_is_not_stored() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'q'), (0x11, 'w')]);
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "qw");
        assert_eq!(word.keys, vec![stroke(0x10), stroke(0x11)]);
        assert!(!word.keys.contains(&stroke(0x39)));
        assert!(adapter.is_empty());
        assert!(!adapter.is_discarding());
    }

    #[test]
    fn several_characters_keep_key_order() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x23, 'р'), (0x17, 'і'), (0x2D, 'ч')]);
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "річ");
        assert_eq!(word.keys, vec![stroke(0x23), stroke(0x17), stroke(0x2D)]);
    }

    #[test]
    fn backspace_removes_last_character_and_keystroke() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a'), (0x11, 'b'), (0x12, 'c')]);
        assert!(adapter
            .handle_with(TypingEvent::Backspace, |_| -> Synthetic { unreachable!() })
            .is_none());
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "ab");
        assert_eq!(word.keys, vec![stroke(0x10), stroke(0x11)]);
    }

    #[test]
    fn translation_error_invalidates_and_blocks_word() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a'), (0x11, 'b')]);
        assert!(press(&mut adapter, 0x12, Err("ошибка")).is_none());
        assert!(adapter.is_discarding());
        assert!(adapter.is_empty());
        // Последующие символы игнорируются, слово не выдаётся.
        assert!(press(&mut adapter, 0x13, Ok('d')).is_none());
        assert!(adapter.is_empty());
        assert!(word_of(&mut adapter).is_none());
    }

    #[test]
    fn dead_key_style_error_invalidates() {
        // Для адаптера dead key — просто ошибка преобразования (C1/C2).
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a')]);
        assert!(press(&mut adapter, 0x1A, Err("DeadKey")).is_none());
        assert!(adapter.is_discarding());
        assert!(word_of(&mut adapter).is_none());
    }

    #[test]
    fn no_character_style_error_invalidates() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a')]);
        assert!(press(&mut adapter, 0x3A, Err("NoCharacter")).is_none());
        assert!(adapter.is_discarding());
        assert!(word_of(&mut adapter).is_none());
    }

    #[test]
    fn error_on_empty_buffer_still_blocks_next_word() {
        let mut adapter = TypingAdapter::new();
        assert!(press(&mut adapter, 0x10, Err("e")).is_none());
        assert!(adapter.is_discarding());
        type_word(&mut adapter, &[(0x11, 'x')]);
        assert!(word_of(&mut adapter).is_none());
    }

    #[test]
    fn collection_resumes_after_word_boundary() {
        let mut adapter = TypingAdapter::new();
        press(&mut adapter, 0x10, Err("e"));
        assert!(word_of(&mut adapter).is_none());
        assert!(!adapter.is_discarding());
        type_word(&mut adapter, &[(0x11, 'o'), (0x12, 'k')]);
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "ok");
        assert_eq!(word.keys, vec![stroke(0x11), stroke(0x12)]);
    }

    #[test]
    fn reset_clears_state_and_allows_new_collection() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a'), (0x11, 'b')]);
        assert!(adapter
            .handle_with(TypingEvent::Reset, |_| -> Synthetic { unreachable!() })
            .is_none());
        assert!(adapter.is_empty());
        assert!(!adapter.is_discarding());
        type_word(&mut adapter, &[(0x12, 'c')]);
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "c");
        assert_eq!(word.keys, vec![stroke(0x12)]);
    }

    #[test]
    fn reset_recovers_from_invalidation() {
        let mut adapter = TypingAdapter::new();
        press(&mut adapter, 0x10, Err("e"));
        adapter.handle_with(TypingEvent::Reset, |_| -> Synthetic { unreachable!() });
        assert!(!adapter.is_discarding());
        type_word(&mut adapter, &[(0x11, 'z')]);
        assert_eq!(word_of(&mut adapter).unwrap().text, "z");
    }

    #[test]
    fn invalidate_blocks_collection_until_boundary() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'a')]);
        assert!(adapter
            .handle_with(TypingEvent::Invalidate, |_| -> Synthetic { unreachable!() })
            .is_none());
        assert!(adapter.is_discarding());
        type_word(&mut adapter, &[(0x11, 'b')]);
        assert!(adapter.is_empty());
        assert!(word_of(&mut adapter).is_none());
        type_word(&mut adapter, &[(0x12, 'c')]);
        assert_eq!(word_of(&mut adapter).unwrap().text, "c");
    }

    #[test]
    fn punctuation_stays_inside_word() {
        let mut adapter = TypingAdapter::new();
        type_word(
            &mut adapter,
            &[
                (0x10, 'd'),
                (0x34, '.'),
                (0x33, ','),
                (0x11, 'o'),
                (0x0C, '-'),
            ],
        );
        let word = word_of(&mut adapter).unwrap();
        assert_eq!(word.text, "d.,o-");
        assert_eq!(word.keys.len(), 5);
        assert_eq!(word.keys[1], stroke(0x34));
    }

    #[test]
    fn only_ascii_space_is_a_boundary() {
        // U+00A0 — обычный символ, не граница.
        let mut adapter = TypingAdapter::new();
        assert!(press(&mut adapter, 0x39, Ok('\u{00A0}')).is_none());
        assert_eq!(adapter.len(), 1);
    }

    #[test]
    fn boundary_on_empty_buffer_yields_nothing() {
        let mut adapter = TypingAdapter::new();
        assert!(word_of(&mut adapter).is_none());
        assert!(word_of(&mut adapter).is_none());
    }

    #[test]
    fn translator_is_called_only_for_character_events() {
        let mut adapter = TypingAdapter::new();
        let calls = std::cell::Cell::new(0);
        let mut run = |event| {
            adapter.handle_with(event, |_| -> Synthetic {
                calls.set(calls.get() + 1);
                Ok('a')
            })
        };
        run(TypingEvent::Backspace);
        run(TypingEvent::Reset);
        run(TypingEvent::Invalidate);
        assert_eq!(calls.get(), 0);
        run(TypingEvent::Character(stroke(0x10)));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn translator_receives_the_same_keystroke() {
        let mut adapter = TypingAdapter::new();
        let expected = stroke(0x2C);
        adapter.handle_with(TypingEvent::Character(expected), |seen| -> Synthetic {
            assert_eq!(*seen, expected);
            Ok('z')
        });
    }

    #[test]
    fn apply_character_result_works_on_plain_buffer() {
        let mut buffer = KeyedWordBuffer::new();
        assert!(apply_character_result(&mut buffer, stroke(0x10), Ok::<_, ()>('x')).is_none());
        assert!(apply_character_result(&mut buffer, stroke(0x11), Err(())).is_none());
        assert!(buffer.is_discarding());
        assert!(apply_character_result(&mut buffer, stroke(0x39), Ok::<_, ()>(' ')).is_none());
        assert!(!buffer.is_discarding());
    }

    #[test]
    fn debug_hides_input() {
        let mut adapter = TypingAdapter::new();
        type_word(&mut adapter, &[(0x10, 'q')]);
        let event = TypingEvent::Character(stroke(0x10));
        assert_eq!(format!("{event:?}"), "Character(KeyStroke(..))");
        let debug = format!("{adapter:?}");
        assert!(!debug.contains('q') && !debug.contains("16"));
    }
}
