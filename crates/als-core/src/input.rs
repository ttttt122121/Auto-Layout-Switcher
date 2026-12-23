//! Абстрактная модель временной обработки вводимого слова.
//!
//! Модуль не знает о Windows и не получает реальные клавиатурные события:
//! вызывающий код сам превращает ввод в [`InputEvent`]. Буфер хранит только
//! текущее слово, истории слов нет, а содержимое никуда не выводится
//! (`Debug` буфера и события [`InputEvent::Char`] символов не показывает).
//!
//! Буфер различает две ситуации, когда текущее слово пропадает без выдачи:
//! [`InputEvent::Reset`] — известная граница, после которой вызывающий код
//! достоверно знает, что начинается новый независимый ввод, и
//! [`InputEvent::Invalidate`] — потеря достоверности текущего слова (например,
//! смена фокуса, неизвестное или защищённое поле, горячие клавиши, навигация,
//! потеря событий), после которой ввод игнорируется до следующей границы
//! слова.

use std::fmt;

/// Максимальная длина слова в Unicode scalar values.
///
/// При попытке добавить символ сверх предела слово считается потерянным.
pub const MAX_WORD_CHARS: usize = 64;

/// Абстрактное событие ввода.
///
/// Символ в [`InputEvent::Char`] не классифицируется: пробелы, знаки и
/// управляющие символы буфер хранит как обычные. Границы слов определяет
/// вызывающий код через [`InputEvent::WordBoundary`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Добавление символа в текущее слово.
    Char(char),
    /// Удаление последнего Unicode scalar value. На пустом буфере в режиме
    /// сбора переводит буфер в состояние отбрасывания: удалён символ вне
    /// текущего слова (например, пробел перед ним), слово больше не цельное.
    Backspace,
    /// Граница слова: выдать накопленное слово и очистить буфер. Из состояния
    /// отбрасывания выводит в обычный сбор, но слово не выдаёт.
    WordBoundary,
    /// Известная граница, после которой вызывающий код достоверно знает, что
    /// начинается новый независимый ввод: очистить слово без выдачи и сразу
    /// начать обычный сбор нового слова.
    Reset,
    /// Потеря достоверности текущего слова (например, смена фокуса,
    /// неизвестное или защищённое поле, горячие клавиши, навигация, потеря
    /// событий): очистить символы и игнорировать `Char` и `Backspace` до
    /// ближайшей [`InputEvent::WordBoundary`] (или [`InputEvent::Reset`]).
    /// Повторный `Invalidate` ничего не меняет.
    Invalidate,
}

impl fmt::Debug for InputEvent {
    /// Вводимый символ намеренно скрыт.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(_) => f.write_str("Char(..)"),
            Self::Backspace => f.write_str("Backspace"),
            Self::WordBoundary => f.write_str("WordBoundary"),
            Self::Reset => f.write_str("Reset"),
            Self::Invalidate => f.write_str("Invalidate"),
        }
    }
}

/// Состояние сбора текущего слова.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// Обычный сбор: символы принимаются.
    Collecting,
    /// Слово недостоверно ([`InputEvent::Invalidate`], `Backspace` на пустом
    /// буфере): ввод игнорируется до границы слова или сброса.
    Discarding,
    /// Частный случай отбрасывания: слово длиннее [`MAX_WORD_CHARS`].
    Overflowed,
}

/// Ограниченный временный буфер текущего слова.
///
/// Размер фиксирован: не более [`MAX_WORD_CHARS`] символов, без выделения
/// памяти и без роста. Очистка перезаписывает символы нулями; полной
/// гарантии затирания без внешних зависимостей нет (оптимизатор может
/// убрать запись).
///
/// Отбрасывание: в состоянии отбрасывания `Char` и `Backspace` игнорируются, а
/// [`InputEvent::WordBoundary`] завершает его без выдачи слова (следующее слово
/// собирается как обычно). В него приводят [`InputEvent::Invalidate`],
/// `Backspace` на пустом буфере в режиме сбора и переполнение. Частичное слово
/// из этого состояния не выдаётся никогда.
///
/// Переполнение: на попытке добавить символ сверх предела накопленная часть
/// отбрасывается, а остаток слова игнорируется до границы слова или сброса.
/// Это то же отбрасывание, отличающееся только признаком
/// [`WordBuffer::is_overflowed`].
pub struct WordBuffer {
    chars: [char; MAX_WORD_CHARS],
    len: usize,
    state: State,
}

impl WordBuffer {
    /// Создаёт пустой буфер.
    pub fn new() -> Self {
        Self {
            chars: ['\0'; MAX_WORD_CHARS],
            len: 0,
            state: State::Collecting,
        }
    }

    /// Применяет событие. Слово выдаётся только для
    /// [`InputEvent::WordBoundary`], если оно непустое и буфер не находится в
    /// состоянии отбрасывания.
    pub fn handle(&mut self, event: InputEvent) -> Option<String> {
        match event {
            InputEvent::Char(c) => {
                self.push(c);
                None
            }
            InputEvent::Backspace => {
                self.backspace();
                None
            }
            InputEvent::WordBoundary => self.finish_word(),
            InputEvent::Reset => {
                self.reset();
                None
            }
            InputEvent::Invalidate => {
                self.invalidate();
                None
            }
        }
    }

    /// Число накопленных Unicode scalar values.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true`, если накопленных символов нет.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true`, если текущее слово переполнено и будет отброшено.
    ///
    /// Частный случай [`WordBuffer::is_discarding`]: потеря достоверности по
    /// другой причине (`Invalidate`, `Backspace` на пустом буфере) сюда не
    /// попадает.
    pub fn is_overflowed(&self) -> bool {
        self.state == State::Overflowed
    }

    /// `true`, если буфер в состоянии отбрасывания (по любой причине, включая
    /// переполнение): символы игнорируются до границы слова или сброса.
    pub fn is_discarding(&self) -> bool {
        self.state != State::Collecting
    }

    fn push(&mut self, c: char) {
        if self.state != State::Collecting {
            return;
        }
        if self.len == MAX_WORD_CHARS {
            self.wipe();
            self.state = State::Overflowed;
            return;
        }
        self.chars[self.len] = c;
        self.len += 1;
    }

    fn backspace(&mut self) {
        // В состоянии отбрасывания содержимое неизвестно: слово остаётся потерянным.
        if self.state != State::Collecting {
            return;
        }
        if self.len == 0 {
            // Удалён символ вне текущего слова (например, пробел перед ним):
            // продолжать сбор так, будто слово цельное, нельзя.
            self.state = State::Discarding;
            return;
        }
        self.len -= 1;
        self.chars[self.len] = '\0';
    }

    fn finish_word(&mut self) -> Option<String> {
        let word = if self.state != State::Collecting || self.len == 0 {
            None
        } else {
            Some(self.chars[..self.len].iter().collect::<String>())
        };
        self.reset();
        word
    }

    /// Известная граница нового независимого ввода: очистка и немедленный
    /// возврат к обычному сбору.
    fn reset(&mut self) {
        self.wipe();
        self.state = State::Collecting;
    }

    /// Потеря достоверности текущего слова: очистка и отбрасывание до границы
    /// слова. Уже переполненный буфер остаётся переполненным (смысл состояния
    /// прежний).
    fn invalidate(&mut self) {
        self.wipe();
        if self.state == State::Collecting {
            self.state = State::Discarding;
        }
    }

    fn wipe(&mut self) {
        self.chars.fill('\0');
        self.len = 0;
    }
}

impl Default for WordBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WordBuffer {
    /// Содержимое буфера намеренно скрыто: только длина и признаки состояния.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WordBuffer")
            .field("len", &self.len)
            .field("overflowed", &self.is_overflowed())
            .field("discarding", &self.is_discarding())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_text(buffer: &mut WordBuffer, text: &str) {
        for c in text.chars() {
            assert_eq!(buffer.handle(InputEvent::Char(c)), None);
        }
    }

    fn boundary(buffer: &mut WordBuffer) -> Option<String> {
        buffer.handle(InputEvent::WordBoundary)
    }

    #[test]
    fn simple_word_is_returned_on_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hello");
        assert_eq!(buffer.len(), 5);
        assert_eq!(boundary(&mut buffer), Some("hello".to_string()));
        assert!(buffer.is_empty());
    }

    #[test]
    fn several_words_in_a_row_without_history() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "one");
        assert_eq!(boundary(&mut buffer), Some("one".to_string()));
        type_text(&mut buffer, "two");
        assert_eq!(boundary(&mut buffer), Some("two".to_string()));
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_removes_last_char() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hellp");
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        type_text(&mut buffer, "o");
        assert_eq!(boundary(&mut buffer), Some("hello".to_string()));
    }

    #[test]
    fn backspace_removes_whole_scalar_not_byte() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "aї😀");
        buffer.handle(InputEvent::Backspace);
        assert_eq!(buffer.len(), 2);
        buffer.handle(InputEvent::Backspace);
        assert_eq!(boundary(&mut buffer), Some("a".to_string()));
    }

    #[test]
    fn backspace_can_empty_the_word() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "ab");
        buffer.handle(InputEvent::Backspace);
        buffer.handle(InputEvent::Backspace);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn empty_buffer_gives_nothing() {
        let mut buffer = WordBuffer::new();
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert_eq!(boundary(&mut buffer), None);
        assert!(buffer.is_empty());
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn reset_discards_word_without_returning_it() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "secret");
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "x");
        assert_eq!(boundary(&mut buffer), Some("x".to_string()));
    }

    #[test]
    fn word_of_exactly_max_length_is_accepted() {
        let mut buffer = WordBuffer::new();
        let word = "a".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &word);
        assert_eq!(buffer.len(), MAX_WORD_CHARS);
        assert!(!buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), Some(word));
    }

    #[test]
    fn limit_counts_scalars_not_bytes() {
        let mut buffer = WordBuffer::new();
        let word = "😀".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &word);
        assert!(!buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), Some(word));
    }

    #[test]
    fn overflow_drops_the_word_and_returns_nothing() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"a".repeat(MAX_WORD_CHARS + 1));
        assert!(buffer.is_overflowed());
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn no_partial_word_after_overflow() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"b".repeat(MAX_WORD_CHARS + 10));
        assert!(buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), None);
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn overflowed_word_ignores_backspace_and_further_chars() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"c".repeat(MAX_WORD_CHARS + 1));
        for _ in 0..(MAX_WORD_CHARS + 5) {
            buffer.handle(InputEvent::Backspace);
        }
        type_text(&mut buffer, "tail");
        assert!(buffer.is_overflowed());
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn recovers_after_overflow_on_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"d".repeat(MAX_WORD_CHARS + 3));
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "ok");
        assert_eq!(boundary(&mut buffer), Some("ok".to_string()));
    }

    #[test]
    fn recovers_after_overflow_on_reset() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"e".repeat(MAX_WORD_CHARS + 3));
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, "next");
        assert_eq!(boundary(&mut buffer), Some("next".to_string()));
    }

    #[test]
    fn cyrillic_and_ukrainian_words() {
        let mut buffer = WordBuffer::new();
        for word in ["привет", "їжак", "ґанок", "Європа", "є", "п'ять"] {
            type_text(&mut buffer, word);
            assert_eq!(boundary(&mut buffer), Some(word.to_string()));
        }
    }

    #[test]
    fn unicode_words() {
        let mut buffer = WordBuffer::new();
        for word in ["日本語", "😀", "e\u{301}"] {
            type_text(&mut buffer, word);
            assert_eq!(boundary(&mut buffer), Some(word.to_string()));
        }
    }

    #[test]
    fn backspace_works_on_scalars_for_combining_marks() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "e\u{301}");
        buffer.handle(InputEvent::Backspace);
        assert_eq!(boundary(&mut buffer), Some("e".to_string()));
    }

    #[test]
    fn only_boundary_returns_a_word() {
        let mut buffer = WordBuffer::new();
        assert_eq!(buffer.handle(InputEvent::Char('x')), None);
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        assert_eq!(buffer.handle(InputEvent::Char('y')), None);
        assert_eq!(buffer.handle(InputEvent::Reset), None);
    }

    #[test]
    fn debug_output_hides_content() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hunter2");
        let debug = format!("{buffer:?}");
        assert!(!debug.contains("hunter2"));
        assert!(debug.contains("len"));
        assert_eq!(format!("{:?}", InputEvent::Char('z')), "Char(..)");
        assert_eq!(format!("{:?}", InputEvent::WordBoundary), "WordBoundary");
    }

    // ---- Invalidate, отбрасывание и Backspace на пустом буфере ----

    fn fresh_discarding_buffer() -> WordBuffer {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "abc");
        assert_eq!(buffer.handle(InputEvent::Invalidate), None);
        buffer
    }

    #[test]
    fn new_buffer_collects_normal_input() {
        let mut buffer = WordBuffer::new();
        assert!(!buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, "word");
        assert!(!buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), Some("word".to_string()));
        assert!(!buffer.is_discarding());
        let mut default = WordBuffer::default();
        type_text(&mut default, "ok");
        assert_eq!(boundary(&mut default), Some("ok".to_string()));
    }

    #[test]
    fn invalidate_after_several_chars_clears_and_starts_discarding() {
        let buffer = fresh_discarding_buffer();
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        assert!(buffer.is_empty());
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn chars_are_ignored_while_discarding() {
        let mut buffer = fresh_discarding_buffer();
        type_text(&mut buffer, "ignored");
        assert!(buffer.is_empty());
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_is_ignored_while_discarding() {
        let mut buffer = fresh_discarding_buffer();
        for _ in 0..10 {
            assert_eq!(buffer.handle(InputEvent::Backspace), None);
        }
        assert!(buffer.is_discarding());
        assert!(buffer.is_empty());
        // Backspace не «разблокирует» буфер: символы по-прежнему игнорируются.
        type_text(&mut buffer, "x");
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn word_boundary_leaves_discarding_without_returning_a_word() {
        let mut buffer = fresh_discarding_buffer();
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        assert!(buffer.is_empty());
    }

    #[test]
    fn no_partial_word_after_invalidate() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "abc");
        buffer.handle(InputEvent::Invalidate);
        type_text(&mut buffer, "def");
        // Ни «abc», ни «def», ни «abcdef».
        assert_eq!(boundary(&mut buffer), None);
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_on_empty_buffer_starts_discarding() {
        let mut buffer = WordBuffer::new();
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, "lost");
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_discarding());
    }

    #[test]
    fn backspace_right_after_boundary_discards_the_next_word() {
        // Пользователь стёр пробел: следующее слово — продолжение прежнего.
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "one");
        assert_eq!(boundary(&mut buffer), Some("one".to_string()));
        buffer.handle(InputEvent::Backspace);
        type_text(&mut buffer, "two");
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "three");
        assert_eq!(boundary(&mut buffer), Some("three".to_string()));
    }

    #[test]
    fn backspace_that_empties_the_word_does_not_discard_but_the_next_one_does() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "a");
        buffer.handle(InputEvent::Backspace);
        assert!(buffer.is_empty());
        assert!(!buffer.is_discarding());
        type_text(&mut buffer, "b");
        assert_eq!(boundary(&mut buffer), Some("b".to_string()));

        type_text(&mut buffer, "c");
        buffer.handle(InputEvent::Backspace);
        buffer.handle(InputEvent::Backspace); // уже удаляется символ вне слова
        assert!(buffer.is_discarding());
        type_text(&mut buffer, "d");
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn normal_input_recovers_after_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "ab");
        buffer.handle(InputEvent::Invalidate);
        type_text(&mut buffer, "x");
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "cd");
        assert!(!buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), Some("cd".to_string()));
        // Backspace после восстановления снова работает как обычно.
        type_text(&mut buffer, "xyz");
        buffer.handle(InputEvent::Backspace);
        assert_eq!(boundary(&mut buffer), Some("xy".to_string()));
    }

    #[test]
    fn repeated_invalidate_is_safe_and_one_boundary_still_recovers() {
        let mut buffer = WordBuffer::new();
        for _ in 0..5 {
            assert_eq!(buffer.handle(InputEvent::Invalidate), None);
            assert!(buffer.is_discarding());
            assert!(!buffer.is_overflowed());
        }
        type_text(&mut buffer, "no");
        // Повторные Invalidate не накапливаются: хватает одной границы.
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "yes");
        assert_eq!(boundary(&mut buffer), Some("yes".to_string()));
    }

    #[test]
    fn invalidate_on_empty_buffer_starts_discarding() {
        let mut buffer = WordBuffer::new();
        assert_eq!(buffer.handle(InputEvent::Invalidate), None);
        assert!(buffer.is_discarding());
        type_text(&mut buffer, "x");
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn invalidate_after_partial_fill_discards_everything() {
        for filled in [1, MAX_WORD_CHARS / 2, MAX_WORD_CHARS - 1, MAX_WORD_CHARS] {
            let mut buffer = WordBuffer::new();
            type_text(&mut buffer, &"p".repeat(filled));
            assert_eq!(buffer.len(), filled);
            buffer.handle(InputEvent::Invalidate);
            assert!(buffer.is_empty(), "filled = {filled}");
            assert!(buffer.is_discarding());
            // Ввод после Invalidate не может привести к переполнению.
            type_text(&mut buffer, &"q".repeat(MAX_WORD_CHARS + 5));
            assert!(!buffer.is_overflowed(), "filled = {filled}");
            assert!(buffer.is_empty());
            assert_eq!(boundary(&mut buffer), None);
            type_text(&mut buffer, "next");
            assert_eq!(boundary(&mut buffer), Some("next".to_string()));
        }
    }

    #[test]
    fn invalidate_event_returns_nothing_and_never_a_word() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "secret");
        assert_eq!(buffer.handle(InputEvent::Invalidate), None);
        assert_eq!(buffer.handle(InputEvent::Invalidate), None);
    }

    // ---- Reset и Invalidate ----

    #[test]
    fn reset_still_discards_word_and_resumes_collecting_at_once() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "secret");
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(buffer.is_empty());
        assert!(!buffer.is_discarding());
        // В отличие от Invalidate, ввод после Reset принимается сразу.
        type_text(&mut buffer, "fresh");
        assert_eq!(boundary(&mut buffer), Some("fresh".to_string()));
    }

    #[test]
    fn reset_and_invalidate_differ_for_input_without_boundary() {
        let mut after_reset = WordBuffer::new();
        type_text(&mut after_reset, "abc");
        after_reset.handle(InputEvent::Reset);
        type_text(&mut after_reset, "def");

        let mut after_invalidate = WordBuffer::new();
        type_text(&mut after_invalidate, "abc");
        after_invalidate.handle(InputEvent::Invalidate);
        type_text(&mut after_invalidate, "def");

        assert_eq!(boundary(&mut after_reset), Some("def".to_string()));
        assert_eq!(boundary(&mut after_invalidate), None);
    }

    #[test]
    fn reset_leaves_discarding_after_invalidate() {
        let mut buffer = fresh_discarding_buffer();
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(!buffer.is_discarding());
        type_text(&mut buffer, "again");
        assert_eq!(boundary(&mut buffer), Some("again".to_string()));
    }

    #[test]
    fn reset_leaves_discarding_after_backspace_on_empty_buffer() {
        let mut buffer = WordBuffer::new();
        buffer.handle(InputEvent::Backspace);
        assert!(buffer.is_discarding());
        buffer.handle(InputEvent::Reset);
        assert!(!buffer.is_discarding());
        type_text(&mut buffer, "ok");
        assert_eq!(boundary(&mut buffer), Some("ok".to_string()));
    }

    // ---- переполнение и Invalidate ----

    #[test]
    fn overflow_is_a_kind_of_discarding() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"a".repeat(MAX_WORD_CHARS + 1));
        assert!(buffer.is_overflowed());
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
        assert!(!buffer.is_discarding());
    }

    #[test]
    fn exactly_max_length_then_invalidate_is_not_an_overflow() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"a".repeat(MAX_WORD_CHARS));
        buffer.handle(InputEvent::Invalidate);
        assert!(!buffer.is_overflowed());
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn invalidate_after_overflow_keeps_the_state_and_recovers_on_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"a".repeat(MAX_WORD_CHARS + 1));
        assert!(buffer.is_overflowed());
        assert_eq!(buffer.handle(InputEvent::Invalidate), None);
        assert!(buffer.is_overflowed());
        assert!(buffer.is_discarding());
        assert!(buffer.is_empty());
        type_text(&mut buffer, "tail");
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_discarding());
        type_text(&mut buffer, "ok");
        assert_eq!(boundary(&mut buffer), Some("ok".to_string()));
    }

    #[test]
    fn invalidate_then_overflow_sized_input_then_recovery() {
        let mut buffer = fresh_discarding_buffer();
        type_text(&mut buffer, &"z".repeat(MAX_WORD_CHARS * 2));
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, &"y".repeat(MAX_WORD_CHARS));
        assert_eq!(boundary(&mut buffer), Some("y".repeat(MAX_WORD_CHARS)));
    }

    #[test]
    fn overflow_still_works_after_recovery_from_invalidate() {
        let mut buffer = fresh_discarding_buffer();
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, &"m".repeat(MAX_WORD_CHARS + 1));
        assert!(buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_after_overflow_recovery_follows_the_empty_buffer_rule() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"n".repeat(MAX_WORD_CHARS + 1));
        assert_eq!(boundary(&mut buffer), None);
        buffer.handle(InputEvent::Backspace);
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());
    }

    // ---- Unicode ----

    #[test]
    fn invalidate_with_cyrillic_and_ukrainian_text() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "привіт");
        buffer.handle(InputEvent::Invalidate);
        type_text(&mut buffer, "їжак");
        assert_eq!(boundary(&mut buffer), None);
        for word in ["Європа", "ґанок", "є", "п'ять", "слово"] {
            type_text(&mut buffer, word);
            assert_eq!(boundary(&mut buffer), Some(word.to_string()));
        }
    }

    #[test]
    fn backspace_on_empty_buffer_with_unicode_following() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "дім");
        assert_eq!(boundary(&mut buffer), Some("дім".to_string()));
        buffer.handle(InputEvent::Backspace);
        type_text(&mut buffer, "日本語😀");
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "e\u{301}😀");
        assert_eq!(boundary(&mut buffer), Some("e\u{301}😀".to_string()));
    }

    #[test]
    fn unicode_overflow_and_invalidate_count_scalars() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"ї".repeat(MAX_WORD_CHARS));
        buffer.handle(InputEvent::Invalidate);
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, &"😀".repeat(MAX_WORD_CHARS + 1));
        assert!(!buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), None);
        let word = "ж".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &word);
        assert_eq!(boundary(&mut buffer), Some(word));
    }

    // ---- Debug ----

    #[test]
    fn debug_shows_state_but_hides_content_after_invalidate() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hunter2");
        buffer.handle(InputEvent::Invalidate);
        type_text(&mut buffer, "пароль");
        let debug = format!("{buffer:?}");
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("пароль"));
        assert!(debug.contains("discarding: true"));
        assert!(debug.contains("overflowed: false"));
        assert_eq!(format!("{:?}", InputEvent::Invalidate), "Invalidate");
    }

    #[test]
    fn collecting_buffer_debug_reports_not_discarding() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "abc");
        let debug = format!("{buffer:?}");
        assert!(debug.contains("len: 3"));
        assert!(debug.contains("discarding: false"));
        assert!(!debug.contains("abc"));
    }
}
