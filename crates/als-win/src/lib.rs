//! Адаптер Windows API для диагностического прототипа.
//!
//! Весь `unsafe` проекта сосредоточен здесь. Крейт читает сведения о
//! раскладках и окне с фокусом и преобразует явно заданную клавишу. Модуль
//! [`hook`] содержит диагностический `WH_KEYBOARD_LL`, который только считает
//! события по типу сообщения. Модуль [`focus`] определяет по классу и стилю
//! окна, является ли элемент с фокусом защищённым полем пароля. Крейт не
//! отправляет ввод, не меняет раскладку и не читает заголовки окон, текст и
//! содержимое полей и коды нажатых клавиш.

#![cfg(windows)]

pub mod capture_session;
pub mod capture_worker;
pub mod focus;
pub mod hook;
mod hook_session;

use std::fmt;
use std::mem::size_of;

use als_core::key::{build_key_state, build_key_state_from_modifiers, KeyStroke, ScanCode};
use als_core::keyed::BufferedWord;
use als_core::physical_word::PhysicalSequence;
use als_core::translate::{
    classify, resolve_single_char, ResolveCharError, TranslateError, TranslateOutcome,
    UNIT_BUFFER_LEN,
};
use als_core::typing::{TypingAdapter, TypingEvent};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutList, MapVirtualKeyExW, ToUnicodeEx, HKL,
    MAPVK_VSC_TO_VK_EX,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};

/// Флаг `wFlags` функции `ToUnicodeEx` (бит 2, значение 4): не изменять
/// состояние клавиатуры, в том числе ожидающую мёртвую клавишу.
/// Поддерживается начиная с Windows 10 версии 1607.
const TO_UNICODE_DONT_CHANGE_STATE: u32 = 4;

/// Ошибка вызова Windows API с понятным текстом.
#[derive(Debug)]
pub struct WinError {
    message: String,
}

impl fmt::Display for WinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WinError {}

fn last_os_error(what: &str) -> WinError {
    WinError {
        message: format!("{what}: {}", std::io::Error::last_os_error()),
    }
}

fn hkl_raw(hkl: HKL) -> u64 {
    hkl.0 as usize as u64
}

fn hwnd_raw(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

/// Одна установленная входная раскладка. HKL сохраняется целиком.
pub struct InstalledLayout {
    index: usize,
    hkl: HKL,
}

impl InstalledLayout {
    /// Порядковый номер в списке, возвращённом Windows.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Полное значение HKL.
    pub fn raw(&self) -> u64 {
        hkl_raw(self.hkl)
    }
}

/// Возвращает все установленные раскладки через `GetKeyboardLayoutList`.
pub fn installed_layouts() -> Result<Vec<InstalledLayout>, WinError> {
    // Вызов без буфера возвращает число раскладок.
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count <= 0 {
        return Err(last_os_error(
            "GetKeyboardLayoutList (запрос числа раскладок)",
        ));
    }

    let mut buffer = vec![HKL(std::ptr::null_mut()); count as usize];
    let written = unsafe { GetKeyboardLayoutList(Some(buffer.as_mut_slice())) };
    if written <= 0 {
        return Err(last_os_error("GetKeyboardLayoutList (чтение списка)"));
    }
    buffer.truncate(written as usize);

    Ok(buffer
        .into_iter()
        .enumerate()
        .map(|(index, hkl)| InstalledLayout { index, hkl })
        .collect())
}

/// Сведения об окне переднего плана и элементе с фокусом.
/// Заголовки окон, введённый текст и содержимое полей не считываются.
pub struct ForegroundInfo {
    pub hwnd: u64,
    pub thread_id: u32,
    pub process_id: u32,
    /// HKL потока foreground-окна.
    pub foreground_thread_hkl: u64,
    /// HWND элемента с фокусом по `GetGUIThreadInfo`, если доступен.
    pub focus_hwnd: Option<u64>,
    pub focus_thread_id: Option<u32>,
    pub focus_process_id: Option<u32>,
    /// HKL потока, которому принадлежит элемент с фокусом.
    pub focus_thread_hkl: Option<u64>,
    /// Текст ошибки `GetGUIThreadInfo`, если вызов не удался.
    pub gui_thread_info_error: Option<String>,
}

/// Читает сведения о foreground-окне. `Ok(None)`, если такого окна нет.
pub fn foreground_info() -> Result<Option<ForegroundInfo>, WinError> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return Ok(None);
    }

    let mut process_id: u32 = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id as *mut u32)) };
    if thread_id == 0 {
        return Err(last_os_error("GetWindowThreadProcessId (foreground-окно)"));
    }
    let foreground_thread_hkl = hkl_raw(unsafe { GetKeyboardLayout(thread_id) });

    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let mut result = ForegroundInfo {
        hwnd: hwnd_raw(hwnd),
        thread_id,
        process_id,
        foreground_thread_hkl,
        focus_hwnd: None,
        focus_thread_id: None,
        focus_process_id: None,
        focus_thread_hkl: None,
        gui_thread_info_error: None,
    };

    match unsafe { GetGUIThreadInfo(thread_id, &mut info) } {
        Ok(()) => {
            if !info.hwndFocus.is_invalid() {
                result.focus_hwnd = Some(hwnd_raw(info.hwndFocus));

                let mut focus_process_id: u32 = 0;
                let focus_thread_id = unsafe {
                    GetWindowThreadProcessId(
                        info.hwndFocus,
                        Some(&mut focus_process_id as *mut u32),
                    )
                };
                if focus_thread_id != 0 {
                    result.focus_thread_id = Some(focus_thread_id);
                    result.focus_process_id = Some(focus_process_id);
                    result.focus_thread_hkl =
                        Some(hkl_raw(unsafe { GetKeyboardLayout(focus_thread_id) }));
                }
            }
        }
        Err(error) => {
            result.gui_thread_info_error = Some(format!("GetGUIThreadInfo: {error}"));
        }
    }

    Ok(Some(result))
}

/// Итог преобразования клавиши в одной раскладке.
pub enum KeyTranslation {
    /// `MapVirtualKeyEx` не сопоставила scan code виртуальной клавише.
    NoVirtualKey,
    /// `ToUnicodeEx` вернула корректный результат.
    Translated(TranslateOutcome),
    /// `ToUnicodeEx` вернула длину, не помещающуюся в буфер.
    Unexpected(TranslateError),
}

/// Результат для одной раскладки: виртуальная клавиша и преобразование.
pub struct LayoutKeyResult {
    pub virtual_key: Option<u32>,
    pub translation: KeyTranslation,
}

/// Преобразует физическую клавишу в символы для указанной раскладки.
///
/// `key_state` — массив состояния клавиатуры (см. `als_core::key::build_key_state`).
/// Состояние клавиатуры системы не изменяется благодаря флагу 4.
pub fn translate_scan_code(
    layout: &InstalledLayout,
    scan_code: ScanCode,
    extended: bool,
    key_state: &[u8; 256],
) -> LayoutKeyResult {
    let virtual_key = unsafe {
        MapVirtualKeyExW(
            scan_code.mapping_code(extended),
            MAPVK_VSC_TO_VK_EX,
            Some(layout.hkl),
        )
    };
    if virtual_key == 0 {
        return LayoutKeyResult {
            virtual_key: None,
            translation: KeyTranslation::NoVirtualKey,
        };
    }

    let mut buffer = [0u16; UNIT_BUFFER_LEN];
    let returned = unsafe {
        ToUnicodeEx(
            virtual_key,
            u32::from(scan_code.value()),
            key_state,
            &mut buffer,
            TO_UNICODE_DONT_CHANGE_STATE,
            Some(layout.hkl),
        )
    };

    let translation = match classify(returned, &buffer) {
        Ok(outcome) => KeyTranslation::Translated(outcome),
        Err(error) => KeyTranslation::Unexpected(error),
    };
    LayoutKeyResult {
        virtual_key: Some(virtual_key),
        translation,
    }
}

/// Причина, по которой одно нажатие не удалось свести к одному символу.
///
/// Варианты не содержат введённый символ или содержимое буфера, поэтому
/// `Debug` и `Display` их не раскрывают. Любая ошибка означает, что текущее
/// слово следует инвалидировать.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStrokeCharError {
    /// `MapVirtualKeyExW` не сопоставила scan code виртуальной клавише.
    NoVirtualKey,
    /// `ToUnicodeEx` вернула длину, не помещающуюся в буфер.
    Translate(TranslateError),
    /// Результат нельзя строго свести к одному допустимому символу.
    Resolve(ResolveCharError),
}

impl fmt::Display for KeyStrokeCharError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoVirtualKey => {
                f.write_str("MapVirtualKeyExW не сопоставила scan code виртуальной клавише")
            }
            Self::Translate(error) => write!(f, "{error}"),
            Self::Resolve(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for KeyStrokeCharError {}

/// Сводит итог `translate_scan_code` к одному символу.
///
/// Чистая функция без вызовов Windows API: используется публичным адаптером
/// [`translate_keystroke_to_char`] и тестируется отдельно.
fn resolve_key_translation(translation: KeyTranslation) -> Result<char, KeyStrokeCharError> {
    match translation {
        KeyTranslation::NoVirtualKey => Err(KeyStrokeCharError::NoVirtualKey),
        KeyTranslation::Unexpected(error) => Err(KeyStrokeCharError::Translate(error)),
        KeyTranslation::Translated(outcome) => {
            resolve_single_char(&outcome).map_err(KeyStrokeCharError::Resolve)
        }
    }
}

/// Преобразует одно нажатие [`KeyStroke`] в один Unicode-символ для явно
/// переданной установленной раскладки.
///
/// Состояние клавиатуры строится из `stroke.modifiers` через
/// [`build_key_state_from_modifiers`] с сохранением раздельных левой и правой
/// сторон; AltGr не определяется. Существующая [`translate_scan_code`]
/// вызывает `MapVirtualKeyExW` и `ToUnicodeEx` с флагом 4, после чего результат
/// строго сводится к одному символу через [`resolve_single_char`]. Dead keys,
/// несколько символов, некорректная UTF-16 и управляющие символы не
/// объединяются и не подменяются: любая ошибка означает инвалидацию слова.
///
/// Раскладка не выбирается автоматически: используется только `layout`.
/// Реальные события hook в эту функцию не передаются.
pub fn translate_keystroke_to_char(
    layout: &InstalledLayout,
    stroke: &KeyStroke,
) -> Result<char, KeyStrokeCharError> {
    let key_state = build_key_state_from_modifiers(&stroke.modifiers);
    let result = translate_scan_code(layout, stroke.scan_code, stroke.extended, &key_state);
    resolve_key_translation(result.translation)
}

/// Причина, по которой клавиша непригодна как буква для раскладки.
///
/// Варианты не содержат символов, scan code и содержимого перевода, поэтому
/// `Debug` и `Display` ничего не раскрывают.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LetterKeyError {
    /// Один из четырёх вариантов не удалось свести к одному символу.
    Translation(KeyStrokeCharError),
    /// Хотя бы один из четырёх вариантов не является буквой.
    NotLetter,
    /// Варианты не эквивалентны друг другу без учёта регистра.
    CaseMismatch,
}

impl fmt::Display for LetterKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Translation(error) => write!(f, "{error}"),
            Self::NotLetter => f.write_str("один из вариантов клавиши не является буквой"),
            Self::CaseMismatch => f.write_str("варианты клавиши различаются без учёта регистра"),
        }
    }
}

impl std::error::Error for LetterKeyError {}

/// Ошибка преобразования всей физической последовательности в одной раскладке.
///
/// Варианты не содержат символов и scan code. Частичное слово никогда не
/// возвращается: любая непригодная клавиша отклоняет всю последовательность.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysicalSequenceError {
    /// Пустая последовательность не превращается в слово.
    Empty,
    /// Клавиша с указанным индексом непригодна.
    Key { index: usize, error: LetterKeyError },
}

impl fmt::Display for PhysicalSequenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("физическая последовательность пуста"),
            Self::Key { index, error } => write!(f, "клавиша {index} непригодна: {error}"),
        }
    }
}

impl std::error::Error for PhysicalSequenceError {}

/// Unicode-эквивалентность односимвольных значений без учёта регистра.
///
/// Сравниваются Unicode-отображения нижнего или верхнего регистра, а не
/// ASCII-регистр.
fn case_equivalent(left: char, right: char) -> bool {
    if left == right {
        return true;
    }
    left.to_lowercase().eq(right.to_lowercase()) || left.to_uppercase().eq(right.to_uppercase())
}

/// Принимает клавишу как букву, только если все четыре варианта Shift/CapsLock
/// дали по одному символу, все символы — буквы и все эквивалентны без учёта
/// регистра. Возвращается символ базового варианта (Shift off, CapsLock off).
///
/// Чистая функция без Windows API: используется [`translate_physical_sequence`]
/// и тестируется отдельно.
fn resolve_letter_variants(
    variants: [Result<char, KeyStrokeCharError>; 4],
) -> Result<char, LetterKeyError> {
    let mut letters = ['\0'; 4];
    for (slot, variant) in letters.iter_mut().zip(variants) {
        *slot = variant.map_err(LetterKeyError::Translation)?;
    }
    if letters.iter().any(|letter| !letter.is_alphabetic()) {
        return Err(LetterKeyError::NotLetter);
    }
    for left in 0..letters.len() {
        for right in (left + 1)..letters.len() {
            if !case_equivalent(letters[left], letters[right]) {
                return Err(LetterKeyError::CaseMismatch);
            }
        }
    }
    Ok(letters[0])
}

/// Преобразует последовательность нажатий в буквенное слово через переданный
/// преобразователь одного варианта.
///
/// Чистая функция без Windows API: для каждой клавиши независимо вычисляются
/// четыре состояния (Shift off/on × CapsLock off/on). Сохранённые в `KeyStroke`
/// модификаторы не читаются: учитываются только scan code и `extended`.
/// Ошибка любой клавиши или пустая последовательность отклоняют всё слово.
fn translate_strokes<I, F>(strokes: I, mut translate: F) -> Result<String, PhysicalSequenceError>
where
    I: IntoIterator<Item = KeyStroke>,
    F: FnMut(ScanCode, bool, &[u8; 256]) -> Result<char, KeyStrokeCharError>,
{
    let key_states = [
        build_key_state(false, false),
        build_key_state(true, false),
        build_key_state(false, true),
        build_key_state(true, true),
    ];
    let mut word = String::new();
    let mut saw_key = false;
    for (index, stroke) in strokes.into_iter().enumerate() {
        saw_key = true;
        let variants = [
            translate(stroke.scan_code, stroke.extended, &key_states[0]),
            translate(stroke.scan_code, stroke.extended, &key_states[1]),
            translate(stroke.scan_code, stroke.extended, &key_states[2]),
            translate(stroke.scan_code, stroke.extended, &key_states[3]),
        ];
        let letter = resolve_letter_variants(variants)
            .map_err(|error| PhysicalSequenceError::Key { index, error })?;
        word.push(letter);
    }
    if !saw_key {
        return Err(PhysicalSequenceError::Empty);
    }
    Ok(word)
}

/// Преобразует всю физическую последовательность в буквенное слово для явно
/// переданной установленной раскладки.
///
/// Для каждой клавиши используются только `scan_code` и `extended` из
/// [`PhysicalSequence`]; снимок модификаторов из `PhysicalKeyId`/`KeyStroke`
/// игнорируется. Независимо вычисляются четыре варианта Shift/CapsLock через
/// существующий [`translate_scan_code`] (`MapVirtualKeyExW` и `ToUnicodeEx` с
/// флагом 4, не изменяющим состояние клавиатуры) и [`resolve_key_translation`].
/// Клавиша принимается, только если все четыре варианта дали по одной букве,
/// эквивалентной без учёта регистра; возвращается символ варианта Shift off,
/// CapsLock off. Dead key, несколько символов, некорректная UTF-16, отсутствие
/// символа, не-буква или расхождение вариантов отклоняют клавишу, а ошибка
/// любой клавиши отклоняет всю последовательность без частичного слова.
///
/// Раскладки обрабатываются независимо: используется только переданный
/// `layout` (обычно элемент [`installed_layouts`]), без выбора активной
/// раскладки и без подмены результата другой раскладкой. Нормализация,
/// транслитерация и автоматическая подмена символов не выполняются.
pub fn translate_physical_sequence(
    layout: &InstalledLayout,
    sequence: &PhysicalSequence,
) -> Result<String, PhysicalSequenceError> {
    translate_strokes(sequence.iter(), |scan_code, extended, key_state| {
        let result = translate_scan_code(layout, scan_code, extended, key_state);
        resolve_key_translation(result.translation)
    })
}

/// Обрабатывает одно событие вызывающего слоя C3 для явно переданной раскладки.
///
/// Для [`TypingEvent::Character`] вызывает [`translate_keystroke_to_char`]; любая
/// ошибка преобразования инвалидирует слово внутри `adapter`, а пробел
/// завершает его. Остальные события передаются без обращения к Windows API.
/// Возвращает слово, завершённое этим событием. Реальные события hook сюда не
/// подключены: вызывающий код пока передаёт только синтетические или явно
/// заданные нажатия.
pub fn handle_typing_event(
    adapter: &mut TypingAdapter,
    layout: &InstalledLayout,
    event: TypingEvent,
) -> Option<BufferedWord> {
    adapter.handle_with(event, |stroke| translate_keystroke_to_char(layout, stroke))
}

#[cfg(test)]
mod tests {
    use super::*;
    use als_core::key::{Modifiers, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN};
    use als_core::physical_word::{
        PhysicalKeyClass, PhysicalKeyId, PhysicalSequence, PhysicalWord, PhysicalWordEvent,
    };

    fn text(units: &[u16]) -> KeyTranslation {
        KeyTranslation::Translated(TranslateOutcome::Text {
            units: units.to_vec(),
        })
    }

    #[test]
    fn no_virtual_key_is_an_error() {
        assert_eq!(
            resolve_key_translation(KeyTranslation::NoVirtualKey),
            Err(KeyStrokeCharError::NoVirtualKey)
        );
    }

    #[test]
    fn translate_error_is_preserved() {
        let error = TranslateError {
            reported: 9,
            capacity: 8,
        };
        assert_eq!(
            resolve_key_translation(KeyTranslation::Unexpected(error.clone())),
            Err(KeyStrokeCharError::Translate(error))
        );
    }

    #[test]
    fn no_character_is_a_resolution_error() {
        assert_eq!(
            resolve_key_translation(KeyTranslation::Translated(TranslateOutcome::NoCharacter)),
            Err(KeyStrokeCharError::Resolve(ResolveCharError::NoCharacter))
        );
    }

    #[test]
    fn dead_key_is_a_resolution_error() {
        assert_eq!(
            resolve_key_translation(KeyTranslation::Translated(TranslateOutcome::DeadKey {
                units: vec![0x00B4]
            })),
            Err(KeyStrokeCharError::Resolve(ResolveCharError::DeadKey))
        );
    }

    #[test]
    fn single_ascii_character_resolves() {
        assert_eq!(resolve_key_translation(text(&[0x0071])), Ok('q'));
    }

    #[test]
    fn space_resolves_as_space() {
        assert_eq!(resolve_key_translation(text(&[0x0020])), Ok(' '));
    }

    #[test]
    fn surrogate_pair_resolves_to_one_character() {
        assert_eq!(resolve_key_translation(text(&[0xD83D, 0xDE00])), Ok('😀'));
    }

    #[test]
    fn multiple_characters_are_rejected() {
        assert_eq!(
            resolve_key_translation(text(&[0x0061, 0x0062])),
            Err(KeyStrokeCharError::Resolve(
                ResolveCharError::MultipleCharacters
            ))
        );
    }

    #[test]
    fn invalid_utf16_is_rejected() {
        for units in [&[0xD800][..], &[0xD83D, 0x0061][..], &[0xDE00, 0xD83D][..]] {
            assert_eq!(
                resolve_key_translation(text(units)),
                Err(KeyStrokeCharError::Resolve(ResolveCharError::InvalidUtf16)),
                "{units:04X?}"
            );
        }
    }

    #[test]
    fn control_character_is_rejected() {
        for unit in [0x0000, 0x0008, 0x001B, 0x007F, 0x0085] {
            assert_eq!(
                resolve_key_translation(text(&[unit])),
                Err(KeyStrokeCharError::Resolve(
                    ResolveCharError::ControlCharacter
                )),
                "{unit:04X}"
            );
        }
    }

    #[test]
    fn empty_text_is_rejected() {
        assert_eq!(
            resolve_key_translation(text(&[])),
            Err(KeyStrokeCharError::Resolve(ResolveCharError::EmptyText))
        );
    }

    #[test]
    fn errors_do_not_expose_input_characters() {
        let error = resolve_key_translation(text(&[0x0071, 0x0077])).unwrap_err();
        assert_eq!(
            error,
            KeyStrokeCharError::Resolve(ResolveCharError::MultipleCharacters)
        );
        let debug = format!("{error:?}");
        let display = error.to_string();
        assert_eq!(display, "результат содержит несколько символов");
        assert!(!debug.contains('q') && !debug.contains('w'));
        assert!(!display.contains('q') && !display.contains('w'));
    }

    fn ok(letter: char) -> Result<char, KeyStrokeCharError> {
        Ok(letter)
    }

    fn resolve_err(error: ResolveCharError) -> Result<char, KeyStrokeCharError> {
        Err(KeyStrokeCharError::Resolve(error))
    }

    fn stroke(scan_code: u8, extended: bool) -> KeyStroke {
        KeyStroke::new(
            ScanCode::new(scan_code).unwrap(),
            extended,
            Modifiers::default(),
        )
    }

    fn physical_sequence(keys: &[(u8, bool, Modifiers)]) -> PhysicalSequence {
        let mut word = PhysicalWord::new();
        for &(scan_code, extended, modifiers) in keys {
            let key = PhysicalKeyId::new(scan_code, extended, modifiers);
            assert!(word
                .handle(PhysicalWordEvent::KeyDown {
                    key,
                    class: PhysicalKeyClass::CandidateLetter,
                })
                .is_none());
            assert!(word.handle(PhysicalWordEvent::KeyUp { key }).is_none());
        }
        let boundary = PhysicalKeyId::new(0x39, false, Modifiers::default());
        let sequence = word
            .handle(PhysicalWordEvent::KeyDown {
                key: boundary,
                class: PhysicalKeyClass::WordBoundary,
            })
            .expect("непустая последовательность");
        assert!(word
            .handle(PhysicalWordEvent::KeyUp { key: boundary })
            .is_none());
        sequence
    }

    #[test]
    fn four_case_variants_of_one_letter_are_accepted() {
        for (variants, expected) in [
            ([ok('a'), ok('A'), ok('A'), ok('a')], 'a'),
            ([ok('я'), ok('Я'), ok('Я'), ok('я')], 'я'),
            ([ok('σ'), ok('Σ'), ok('Σ'), ok('σ')], 'σ'),
            ([ok('ß'), ok('ẞ'), ok('ẞ'), ok('ß')], 'ß'),
        ] {
            assert_eq!(resolve_letter_variants(variants), Ok(expected));
        }
    }

    #[test]
    fn four_identical_letters_are_accepted() {
        assert_eq!(
            resolve_letter_variants([ok('Ж'), ok('Ж'), ok('Ж'), ok('Ж')]),
            Ok('Ж')
        );
        assert_eq!(
            resolve_letter_variants([ok('A'), ok('A'), ok('A'), ok('A')]),
            Ok('A')
        );
    }

    #[test]
    fn different_letters_are_rejected() {
        assert_eq!(
            resolve_letter_variants([ok('a'), ok('b'), ok('a'), ok('a')]),
            Err(LetterKeyError::CaseMismatch)
        );
        assert_eq!(
            resolve_letter_variants([ok('я'), ok('ю'), ok('Я'), ok('я')]),
            Err(LetterKeyError::CaseMismatch)
        );
    }

    #[test]
    fn letter_and_punctuation_are_rejected() {
        assert_eq!(
            resolve_letter_variants([ok('a'), ok('.'), ok('A'), ok('a')]),
            Err(LetterKeyError::NotLetter)
        );
        assert_eq!(
            resolve_letter_variants([ok('я'), ok('Я'), ok('-'), ok('я')]),
            Err(LetterKeyError::NotLetter)
        );
    }

    #[test]
    fn missing_character_rejects_key() {
        assert_eq!(
            resolve_letter_variants([
                resolve_err(ResolveCharError::NoCharacter),
                ok('a'),
                ok('A'),
                ok('a'),
            ]),
            Err(LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                ResolveCharError::NoCharacter
            )))
        );
    }

    #[test]
    fn dead_key_rejects_key() {
        assert_eq!(
            resolve_letter_variants([
                ok('a'),
                resolve_err(ResolveCharError::DeadKey),
                ok('A'),
                ok('a'),
            ]),
            Err(LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                ResolveCharError::DeadKey
            )))
        );
    }

    #[test]
    fn multiple_characters_reject_key() {
        assert_eq!(
            resolve_letter_variants([
                ok('a'),
                ok('A'),
                resolve_err(ResolveCharError::MultipleCharacters),
                ok('a'),
            ]),
            Err(LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                ResolveCharError::MultipleCharacters
            )))
        );
    }

    #[test]
    fn invalid_utf16_rejects_key() {
        assert_eq!(
            resolve_letter_variants([
                ok('a'),
                ok('A'),
                ok('A'),
                resolve_err(ResolveCharError::InvalidUtf16),
            ]),
            Err(LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                ResolveCharError::InvalidUtf16
            )))
        );
    }

    #[test]
    fn windows_translation_errors_reject_key() {
        let translate_error = TranslateError {
            reported: 9,
            capacity: 8,
        };
        assert_eq!(
            resolve_letter_variants([
                Err(KeyStrokeCharError::NoVirtualKey),
                ok('a'),
                ok('A'),
                ok('a'),
            ]),
            Err(LetterKeyError::Translation(
                KeyStrokeCharError::NoVirtualKey
            ))
        );
        assert_eq!(
            resolve_letter_variants([
                ok('a'),
                ok('A'),
                Err(KeyStrokeCharError::Translate(translate_error.clone())),
                ok('a'),
            ]),
            Err(LetterKeyError::Translation(KeyStrokeCharError::Translate(
                translate_error
            )))
        );
    }

    #[test]
    fn unicode_case_equivalence_is_not_ascii_only() {
        assert!(case_equivalent('Ä', 'ä'));
        assert!(case_equivalent('Я', 'я'));
        assert!(case_equivalent('Σ', 'ς'));
        assert!(case_equivalent('ẞ', 'ß'));
        assert!(!case_equivalent('a', 'b'));
        assert!(!case_equivalent('я', 'ю'));
    }

    #[test]
    fn errors_do_not_expose_letters_or_scan_codes() {
        let error = resolve_letter_variants([ok('q'), ok('W'), ok('q'), ok('q')]).unwrap_err();
        assert_eq!(error, LetterKeyError::CaseMismatch);
        let sequence_error = PhysicalSequenceError::Key { index: 3, error };
        for rendered in [format!("{sequence_error:?}"), sequence_error.to_string()] {
            assert!(!rendered.contains('q'));
            assert!(!rendered.contains('W'));
            assert!(!rendered.contains("0x"));
        }
        assert_eq!(
            PhysicalSequenceError::Empty.to_string(),
            "физическая последовательность пуста"
        );
    }

    #[test]
    fn empty_sequence_is_rejected_without_calling_translator() {
        let mut calls = 0;
        let result = translate_strokes(std::iter::empty::<KeyStroke>(), |_, _, _| {
            calls += 1;
            ok('a')
        });
        assert_eq!(result, Err(PhysicalSequenceError::Empty));
        assert_eq!(calls, 0);
    }

    #[test]
    fn one_bad_key_rejects_whole_sequence_without_partial_word() {
        let strokes = [
            stroke(0x10, false),
            stroke(0x11, false),
            stroke(0x12, false),
        ];
        let mut calls = 0;
        let result = translate_strokes(strokes, |scan_code, _, _| {
            calls += 1;
            match scan_code.value() {
                0x10 => ok('a'),
                0x11 => resolve_err(ResolveCharError::DeadKey),
                _ => ok('z'),
            }
        });
        assert_eq!(
            result,
            Err(PhysicalSequenceError::Key {
                index: 1,
                error: LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                    ResolveCharError::DeadKey
                )),
            })
        );
        assert_eq!(calls, 8, "клавиши после первой ошибки не обрабатываются");
    }

    #[test]
    fn extended_and_plain_scan_codes_remain_distinct() {
        let strokes = [stroke(0x1E, false), stroke(0x1E, true)];
        let mut seen = Vec::new();
        let result = translate_strokes(strokes, |scan_code, extended, _| {
            seen.push((scan_code, extended));
            ok(if extended { 'б' } else { 'а' })
        });
        assert_eq!(result, Ok("аб".to_string()));
        let plain = ScanCode::new(0x1E).unwrap();
        assert_eq!(
            seen,
            vec![
                (plain, false),
                (plain, false),
                (plain, false),
                (plain, false),
                (plain, true),
                (plain, true),
                (plain, true),
                (plain, true),
            ]
        );
    }

    #[test]
    fn stored_key_modifiers_do_not_affect_four_variants() {
        let all_modifiers = Modifiers {
            left_shift: true,
            right_shift: true,
            left_ctrl: true,
            right_ctrl: true,
            left_alt: true,
            right_alt: true,
            left_win: true,
            right_win: true,
            caps_lock: true,
        };
        let plain_sequence = physical_sequence(&[(0x10, false, Modifiers::default())]);
        let modified_sequence = physical_sequence(&[(0x10, false, all_modifiers)]);

        let mut plain_states = Vec::new();
        let mut modified_states = Vec::new();
        let plain_result = translate_strokes(plain_sequence.iter(), |_, _, state| {
            plain_states.push(*state);
            ok('a')
        });
        let modified_result = translate_strokes(modified_sequence.iter(), |_, _, state| {
            modified_states.push(*state);
            ok('a')
        });

        assert_eq!(plain_result, Ok("a".to_string()));
        assert_eq!(modified_result, plain_result);
        assert_eq!(modified_states, plain_states);
        assert_eq!(
            plain_states,
            vec![
                build_key_state(false, false),
                build_key_state(true, false),
                build_key_state(false, true),
                build_key_state(true, true),
            ]
        );
        for state in &plain_states {
            for vk in [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN] {
                assert_eq!(state[vk], 0);
            }
        }
    }

    #[test]
    fn layout_results_are_independent() {
        let sequence = physical_sequence(&[(0x10, false, Modifiers::default())]);
        let failed = translate_strokes(sequence.iter(), |_, _, _| {
            resolve_err(ResolveCharError::NoCharacter)
        });
        let succeeded = translate_strokes(sequence.iter(), |_, _, _| ok('z'));
        assert_eq!(
            failed,
            Err(PhysicalSequenceError::Key {
                index: 0,
                error: LetterKeyError::Translation(KeyStrokeCharError::Resolve(
                    ResolveCharError::NoCharacter
                )),
            })
        );
        assert_eq!(succeeded, Ok("z".to_string()));
    }
}
