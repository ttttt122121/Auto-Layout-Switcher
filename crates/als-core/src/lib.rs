//! Независимое от Windows ядро Auto Layout Switcher.
//!
//! На этапе 0 содержит только чистую логику, нужную диагностической
//! программе: разбор HKL, проверку scan code, построение состояния
//! клавиатуры и трактовку результата `ToUnicodeEx`. На этапе 2 добавлена
//! классификация элемента с фокусом по классу и стилю окна. На этапе 3
//! добавлена абстрактная модель временного буфера вводимого слова, а в её
//! блоке B — абстрактная модель физических клавиш, синхронизированная с
//! буфером слова. На этапе 3 (блок C3) добавлен вызывающий слой `typing`. В D2.1 добавлена
//! модель физического события `raw_key`, в D2.2 — SPSC-очередь `queue`,
//! в D2.3 — отслеживание модификаторов `modifier`. В D2.5.2B1 добавлены чистое
//! декодирование сырых полей hook `hook_event` и ядро захвата `capture`
//! (классификация, публикация в очередь, агрегированные счётчики).

#![forbid(unsafe_code)]

pub mod capture;
pub mod focus;
pub mod hkl;
pub mod hook_event;
pub mod input;
pub mod key;
pub mod keyed;
pub mod modifier;
pub mod physical_word;
pub mod queue;
pub mod raw_key;
pub mod stream;
pub mod translate;
pub mod typing;
