//! Компактная модель физического клавиатурного события ([`RawKeyEvent`]) по
//! данным `KBDLLHOOKSTRUCT`.
//!
//! Модуль не знает о Windows и ничего не читает из системы: числовые поля
//! передаёт вызывающий код. Здесь только модель, проверка допустимости и
//! упаковка в `u64` для очереди на атомарных слотах. Из события нельзя
//! вывести символ; AltGr не определяется, левые и правые Ctrl/Alt не
//! различаются и не объединяются (признака стороны в `KBDLLHOOKSTRUCT` нет —
//! её задают `vkCode` и `extended`). Временных меток, текста, символов и
//! порядковых номеров в событии нет; текущая очередь использует sticky
//! overflow без номеров последовательности и счётчика потерь.
//!
//! # Поля и флаги `KBDLLHOOKSTRUCT`
//!
//! * `vkCode` — виртуальная клавиша `1..=254` (значения `0` и `255` не
//!   допускаются);
//! * `scanCode` — одно значение `0..=0xFF`; `0` допустим (инъекции только по
//!   `vkCode`). Значение больше `0xFF` — явная ошибка: оно не помещается в
//!   модель и не обрезается. По описанию `SendInput` с `KEYEVENTF_UNICODE`
//!   (`vkCode = 0xE7`, `VK_PACKET`) в `scanCode` приходит код Unicode, а не
//!   аппаратный код клавиши (на Windows не проверялось). Числовой `vkCode`
//!   `0xE7` проходит проверку диапазона: при коде Unicode больше `0xFF`
//!   создание завершается `ScanCodeOutOfRange`, а при значении не больше
//!   `0xFF` событие по диапазону неотличимо от обычного. Семантику
//!   `VK_PACKET`, как и `VK_PROCESSKEY` (`0xE5`), модель не представляет:
//!   будущий вызывающий код обязан считать такие события и любую ошибку
//!   создания потерей достоверности и не использовать `scanCode` как символ;
//! * `flags`: `LLKHF_EXTENDED` (`0x01`), `LLKHF_LOWER_IL_INJECTED` (`0x02`),
//!   `LLKHF_INJECTED` (`0x10`), `LLKHF_ALTDOWN` (`0x20`), `LLKHF_UP` (`0x80`).
//!   Любой другой бит (включая зарезервированные `0x04`, `0x08`, `0x40` и
//!   биты `8..=31`) — ошибка, а не игнорируется.
//!
//! Направление берётся только из `LLKHF_UP`; тип сообщения (`WM_KEYDOWN` и
//! `WM_SYSKEYDOWN`) в событие не входит. `LLKHF_LOWER_IL_INJECTED` без
//! `LLKHF_INJECTED` запрещён (по документации первый уточняет второй).
//!
//! # Упаковка в `u64`
//!
//! ```text
//! биты  0..=7   vkCode (1..=254)
//! биты  8..=15  scanCode (0..=255)
//! бит   16      key-up (0 — down, 1 — up)
//! бит   17      extended
//! бит   18      injected
//! бит   19      lower-integrity injected
//! бит   20      alt-down
//! биты 21..=31  зарезервированы, обязаны быть нулями
//! биты 32..=63  зарезервированы, обязаны быть нулями; очередь хранит
//!               только результат `RawKeyEvent::pack()`, номера
//!               последовательности в текущей реализации не используются
//! ```
//!
//! [`RawKeyEvent::unpack`] принимает только «чистое» событие: ненулевые
//! зарезервированные биты, включая старшие 32, — [`RawKeyError::ReservedBits`].
//! Текущая очередь хранит в слоте только результат [`RawKeyEvent::pack`] со
//! старшими 32 битами, равными нулю; [`PAYLOAD_MASK`] выделяет младшие 32
//! бита представления события. Слот из одних нулей не распаковывается
//! (`vkCode = 0`).
//!
//! # Приватность
//!
//! `Debug` события, флагов и ошибок не показывает ни коды клавиш, ни флаги:
//! [`RawKeyFlags`] и [`RawKeyEvent`] выводят только имя с `(..)`, варианты
//! ошибок не содержат значений.

use std::fmt;

/// `LLKHF_EXTENDED`: расширенная клавиша.
pub const LLKHF_EXTENDED: u32 = 0x01;
/// `LLKHF_LOWER_IL_INJECTED`: событие внедрено процессом с более низким
/// уровнем целостности.
pub const LLKHF_LOWER_IL_INJECTED: u32 = 0x02;
/// `LLKHF_INJECTED`: событие внедрено (любым процессом).
pub const LLKHF_INJECTED: u32 = 0x10;
/// `LLKHF_ALTDOWN`: контекстный код — Alt нажат.
pub const LLKHF_ALTDOWN: u32 = 0x20;
/// `LLKHF_UP`: клавиша отпускается.
pub const LLKHF_UP: u32 = 0x80;

/// Все известные биты `flags`.
const KNOWN_FLAGS: u32 =
    LLKHF_EXTENDED | LLKHF_LOWER_IL_INJECTED | LLKHF_INJECTED | LLKHF_ALTDOWN | LLKHF_UP;

/// Маска младших 32 битов `u64`, в которых размещено событие; биты `21..=31`
/// внутри маски зарезервированы и обязаны быть нулями.
pub const PAYLOAD_MASK: u64 = 0xFFFF_FFFF;

const BIT_UP: u64 = 1 << 16;
const BIT_EXTENDED: u64 = 1 << 17;
const BIT_INJECTED: u64 = 1 << 18;
const BIT_LOWER_IL: u64 = 1 << 19;
const BIT_ALT_DOWN: u64 = 1 << 20;
/// Биты упаковки, которые обязаны быть нулями: `21..=63`.
const RESERVED_MASK: u64 = !((1u64 << 21) - 1);

/// Направление нажатия.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTransition {
    Down,
    Up,
}

/// Флаги события, соответствующие `LLKHF_*` (без направления).
///
/// `Debug` скрывает значения флагов.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct RawKeyFlags {
    /// `LLKHF_EXTENDED`.
    pub extended: bool,
    /// `LLKHF_INJECTED`.
    pub injected: bool,
    /// `LLKHF_LOWER_IL_INJECTED`; допустим только вместе с `injected`.
    pub lower_il_injected: bool,
    /// `LLKHF_ALTDOWN`.
    pub alt_down: bool,
}

impl fmt::Debug for RawKeyFlags {
    /// Значения флагов намеренно скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawKeyFlags(..)")
    }
}

/// Причина отказа создать или распаковать [`RawKeyEvent`]. Варианты не
/// содержат значений, поэтому ошибка не раскрывает данные клавиши.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKeyError {
    /// `vkCode` вне диапазона `1..=254`.
    VkCodeOutOfRange,
    /// `scanCode` больше `0xFF`.
    ScanCodeOutOfRange,
    /// В `flags` есть неизвестный или зарезервированный бит.
    UnknownFlagBits,
    /// `LLKHF_LOWER_IL_INJECTED` без `LLKHF_INJECTED`.
    LowerIlWithoutInjected,
    /// Ненулевые зарезервированные биты упакованного значения.
    ReservedBits,
}

impl fmt::Display for RawKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::VkCodeOutOfRange => "vkCode вне допустимого диапазона",
            Self::ScanCodeOutOfRange => "scanCode вне допустимого диапазона",
            Self::UnknownFlagBits => "неизвестные или зарезервированные биты флагов",
            Self::LowerIlWithoutInjected => "признак lower-IL injected без признака injected",
            Self::ReservedBits => "ненулевые зарезервированные биты упаковки",
        };
        f.write_str(text)
    }
}

impl std::error::Error for RawKeyError {}

/// Одно физическое клавиатурное событие. Существует только в допустимом
/// состоянии: поля приватны, создание проверяется.
///
/// `Debug` скрывает все поля.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RawKeyEvent {
    vk_code: u8,
    scan_code: u8,
    transition: KeyTransition,
    flags: RawKeyFlags,
}

impl RawKeyEvent {
    /// Создаёт событие из типизированных полей.
    ///
    /// Ошибки: `vkCode` вне `1..=254` и `lower_il_injected` без `injected`.
    pub fn new(
        vk_code: u8,
        scan_code: u8,
        transition: KeyTransition,
        flags: RawKeyFlags,
    ) -> Result<Self, RawKeyError> {
        if vk_code == 0 || vk_code == 0xFF {
            return Err(RawKeyError::VkCodeOutOfRange);
        }
        if flags.lower_il_injected && !flags.injected {
            return Err(RawKeyError::LowerIlWithoutInjected);
        }
        Ok(Self {
            vk_code,
            scan_code,
            transition,
            flags,
        })
    }

    /// Создаёт событие из сырых полей `KBDLLHOOKSTRUCT` (`vkCode`, `scanCode`,
    /// `flags`). Порядок проверок: `vkCode`, `scanCode`, неизвестные биты
    /// `flags`, комбинация `LOWER_IL_INJECTED`/`INJECTED`.
    pub fn from_hook_fields(vk_code: u32, scan_code: u32, flags: u32) -> Result<Self, RawKeyError> {
        let vk_code = u8::try_from(vk_code).map_err(|_| RawKeyError::VkCodeOutOfRange)?;
        if vk_code == 0 || vk_code == 0xFF {
            return Err(RawKeyError::VkCodeOutOfRange);
        }
        let scan_code = u8::try_from(scan_code).map_err(|_| RawKeyError::ScanCodeOutOfRange)?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(RawKeyError::UnknownFlagBits);
        }
        let transition = if flags & LLKHF_UP != 0 {
            KeyTransition::Up
        } else {
            KeyTransition::Down
        };
        let flags = RawKeyFlags {
            extended: flags & LLKHF_EXTENDED != 0,
            injected: flags & LLKHF_INJECTED != 0,
            lower_il_injected: flags & LLKHF_LOWER_IL_INJECTED != 0,
            alt_down: flags & LLKHF_ALTDOWN != 0,
        };
        Self::new(vk_code, scan_code, transition, flags)
    }

    /// Виртуальная клавиша (`1..=254`). Не смешивать со scan code.
    pub fn vk_code(&self) -> u8 {
        self.vk_code
    }

    /// Scan code (`0..=255`). Не смешивать с `vkCode`.
    pub fn scan_code(&self) -> u8 {
        self.scan_code
    }

    /// Направление нажатия.
    pub fn transition(&self) -> KeyTransition {
        self.transition
    }

    /// `true` для отпускания клавиши.
    pub fn is_key_up(&self) -> bool {
        self.transition == KeyTransition::Up
    }

    /// Флаги события (без направления).
    pub fn flags(&self) -> RawKeyFlags {
        self.flags
    }

    /// Детерминированная упаковка; старшие 32 бита и биты `21..=31` равны нулю.
    pub fn pack(&self) -> u64 {
        let mut packed = u64::from(self.vk_code) | (u64::from(self.scan_code) << 8);
        if self.is_key_up() {
            packed |= BIT_UP;
        }
        if self.flags.extended {
            packed |= BIT_EXTENDED;
        }
        if self.flags.injected {
            packed |= BIT_INJECTED;
        }
        if self.flags.lower_il_injected {
            packed |= BIT_LOWER_IL;
        }
        if self.flags.alt_down {
            packed |= BIT_ALT_DOWN;
        }
        packed
    }

    /// Восстанавливает событие. Ненулевые зарезервированные биты дают
    /// [`RawKeyError::ReservedBits`] (проверяются первыми), затем применяются
    /// те же правила, что и при создании (`vkCode`, комбинация флагов).
    pub fn unpack(packed: u64) -> Result<Self, RawKeyError> {
        if packed & RESERVED_MASK != 0 {
            return Err(RawKeyError::ReservedBits);
        }
        let transition = if packed & BIT_UP != 0 {
            KeyTransition::Up
        } else {
            KeyTransition::Down
        };
        let flags = RawKeyFlags {
            extended: packed & BIT_EXTENDED != 0,
            injected: packed & BIT_INJECTED != 0,
            lower_il_injected: packed & BIT_LOWER_IL != 0,
            alt_down: packed & BIT_ALT_DOWN != 0,
        };
        Self::new(
            (packed & 0xFF) as u8,
            ((packed >> 8) & 0xFF) as u8,
            transition,
            flags,
        )
    }
}

impl fmt::Debug for RawKeyEvent {
    /// Коды клавиш и флаги намеренно скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RawKeyEvent(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(extended: bool, injected: bool, lower: bool, alt: bool) -> RawKeyFlags {
        RawKeyFlags {
            extended,
            injected,
            lower_il_injected: lower,
            alt_down: alt,
        }
    }

    #[test]
    fn creates_valid_event_and_exposes_fields() {
        let event =
            RawKeyEvent::new(0x41, 0x1E, KeyTransition::Down, RawKeyFlags::default()).unwrap();
        assert_eq!(event.vk_code(), 0x41);
        assert_eq!(event.scan_code(), 0x1E);
        assert_eq!(event.transition(), KeyTransition::Down);
        assert!(!event.is_key_up());
        assert_eq!(event.flags(), RawKeyFlags::default());
    }

    #[test]
    fn plain_key_down_from_hook_fields() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, 0).unwrap();
        assert_eq!(event.transition(), KeyTransition::Down);
        assert_eq!(event.flags(), RawKeyFlags::default());
        assert_eq!((event.vk_code(), event.scan_code()), (0x41, 0x1E));
    }

    #[test]
    fn plain_key_up_from_hook_fields() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_UP).unwrap();
        assert_eq!(event.transition(), KeyTransition::Up);
        assert!(event.is_key_up());
        assert_eq!(event.flags(), RawKeyFlags::default());
    }

    #[test]
    fn extended_event() {
        let event = RawKeyEvent::from_hook_fields(0xA3, 0x1D, LLKHF_EXTENDED).unwrap();
        assert_eq!(event.flags(), flags(true, false, false, false));
    }

    #[test]
    fn injected_event() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED).unwrap();
        assert_eq!(event.flags(), flags(false, true, false, false));
    }

    #[test]
    fn lower_integrity_injected_event() {
        let event =
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED)
                .unwrap();
        assert_eq!(event.flags(), flags(false, true, true, false));
    }

    #[test]
    fn injected_and_lower_il_are_distinguished() {
        let plain = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED).unwrap();
        let lower =
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED)
                .unwrap();
        assert_ne!(plain, lower);
        assert_ne!(plain.pack(), lower.pack());
    }

    #[test]
    fn alt_down_event() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_ALTDOWN).unwrap();
        assert_eq!(event.flags(), flags(false, false, false, true));
    }

    #[test]
    fn all_valid_flag_combinations_round_trip() {
        for known in 0..32u32 {
            let bit = |n: u32, flag: u32| if (known >> n) & 1 != 0 { flag } else { 0 };
            let raw = bit(0, LLKHF_EXTENDED)
                | bit(1, LLKHF_INJECTED)
                | bit(2, LLKHF_LOWER_IL_INJECTED)
                | bit(3, LLKHF_ALTDOWN)
                | bit(4, LLKHF_UP);
            let lower_without_injected =
                raw & LLKHF_LOWER_IL_INJECTED != 0 && raw & LLKHF_INJECTED == 0;
            let result = RawKeyEvent::from_hook_fields(0x20, 0x39, raw);
            if lower_without_injected {
                assert_eq!(
                    result,
                    Err(RawKeyError::LowerIlWithoutInjected),
                    "{raw:#04X}"
                );
                continue;
            }
            let event = result.unwrap();
            assert_eq!(event.is_key_up(), raw & LLKHF_UP != 0);
            assert_eq!(event.flags().extended, raw & LLKHF_EXTENDED != 0);
            assert_eq!(event.flags().injected, raw & LLKHF_INJECTED != 0);
            assert_eq!(
                event.flags().lower_il_injected,
                raw & LLKHF_LOWER_IL_INJECTED != 0
            );
            assert_eq!(event.flags().alt_down, raw & LLKHF_ALTDOWN != 0);
            assert_eq!(RawKeyEvent::unpack(event.pack()), Ok(event));
        }
    }

    #[test]
    fn pack_unpack_round_trip_over_all_vk_and_scan_codes() {
        for vk in 1..=254u8 {
            for scan in 0..=255u8 {
                let event = RawKeyEvent::new(
                    vk,
                    scan,
                    if scan % 2 == 0 {
                        KeyTransition::Down
                    } else {
                        KeyTransition::Up
                    },
                    flags(vk % 2 == 0, true, scan % 3 == 0, vk % 5 == 0),
                )
                .unwrap();
                assert_eq!(RawKeyEvent::unpack(event.pack()), Ok(event));
            }
        }
    }

    #[test]
    fn pack_layout_is_fixed() {
        let event =
            RawKeyEvent::new(0xFE, 0x01, KeyTransition::Up, flags(true, true, true, true)).unwrap();
        assert_eq!(event.pack(), 0x1F_01FE);
        let down =
            RawKeyEvent::new(0x01, 0xFF, KeyTransition::Down, RawKeyFlags::default()).unwrap();
        assert_eq!(down.pack(), 0xFF01);
        assert_eq!(event.pack() & !PAYLOAD_MASK, 0);
    }

    #[test]
    fn boundary_vk_codes() {
        assert!(RawKeyEvent::from_hook_fields(1, 0, 0).is_ok());
        assert!(RawKeyEvent::from_hook_fields(254, 0, 0).is_ok());
        assert!(RawKeyEvent::new(1, 0, KeyTransition::Down, RawKeyFlags::default()).is_ok());
        assert!(RawKeyEvent::new(254, 0, KeyTransition::Down, RawKeyFlags::default()).is_ok());
    }

    #[test]
    fn boundary_scan_codes() {
        assert!(RawKeyEvent::from_hook_fields(0x41, 0, 0).is_ok());
        assert!(RawKeyEvent::from_hook_fields(0x41, 0xFF, 0).is_ok());
    }

    #[test]
    fn rejects_vk_code_out_of_range() {
        for vk in [0u32, 255, 256, 0x1_0000, u32::MAX] {
            assert_eq!(
                RawKeyEvent::from_hook_fields(vk, 0x1E, 0),
                Err(RawKeyError::VkCodeOutOfRange),
                "{vk}"
            );
        }
        for vk in [0u8, 255] {
            assert_eq!(
                RawKeyEvent::new(vk, 0, KeyTransition::Down, RawKeyFlags::default()),
                Err(RawKeyError::VkCodeOutOfRange)
            );
        }
    }

    #[test]
    fn rejects_scan_code_out_of_range() {
        for scan in [0x100u32, 0x1E00, 0xE11D, u32::MAX] {
            assert_eq!(
                RawKeyEvent::from_hook_fields(0x41, scan, 0),
                Err(RawKeyError::ScanCodeOutOfRange),
                "{scan}"
            );
        }
    }

    #[test]
    fn rejects_unknown_and_reserved_flag_bits() {
        let known =
            LLKHF_EXTENDED | LLKHF_LOWER_IL_INJECTED | LLKHF_INJECTED | LLKHF_ALTDOWN | LLKHF_UP;
        for bit_index in 0..32 {
            let bit = 1u32 << bit_index;
            if known & bit != 0 {
                continue;
            }
            assert_eq!(
                RawKeyEvent::from_hook_fields(0x41, 0x1E, bit),
                Err(RawKeyError::UnknownFlagBits),
                "{bit:#X}"
            );
            // Неизвестный бит не прячется за допустимыми.
            assert_eq!(
                RawKeyEvent::from_hook_fields(0x41, 0x1E, bit | LLKHF_UP | LLKHF_EXTENDED),
                Err(RawKeyError::UnknownFlagBits),
                "{bit:#X}"
            );
        }
        assert_eq!(
            RawKeyEvent::from_hook_fields(0x41, 0x1E, u32::MAX),
            Err(RawKeyError::UnknownFlagBits)
        );
    }

    #[test]
    fn from_hook_fields_reports_errors_in_documented_order() {
        // Ошибка vkCode важнее ошибок scanCode и flags (включая граничные 0 и 255).
        for vk in [0u32, 0xFF, 0x100, u32::MAX] {
            assert_eq!(
                RawKeyEvent::from_hook_fields(vk, 0x100, 0x04),
                Err(RawKeyError::VkCodeOutOfRange),
                "{vk:#X}"
            );
        }
        // Ошибка scanCode важнее неизвестных битов flags.
        assert_eq!(
            RawKeyEvent::from_hook_fields(0x41, 0x100, 0x04),
            Err(RawKeyError::ScanCodeOutOfRange)
        );
        // Неизвестные биты flags важнее недопустимой комбинации lower-IL/injected.
        assert_eq!(
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_LOWER_IL_INJECTED | 0x04),
            Err(RawKeyError::UnknownFlagBits)
        );
        assert_eq!(
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_LOWER_IL_INJECTED),
            Err(RawKeyError::LowerIlWithoutInjected)
        );
    }

    #[test]
    fn rejects_lower_il_without_injected() {
        assert_eq!(
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_LOWER_IL_INJECTED),
            Err(RawKeyError::LowerIlWithoutInjected)
        );
        assert_eq!(
            RawKeyEvent::new(
                0x41,
                0x1E,
                KeyTransition::Down,
                flags(false, false, true, false)
            ),
            Err(RawKeyError::LowerIlWithoutInjected)
        );
    }

    #[test]
    fn vk_packet_and_processkey_are_representable_but_not_special_cased() {
        for (vk, scan) in [(0xE7u32, 0x41u32), (0xE5, 0x1E)] {
            let event = RawKeyEvent::from_hook_fields(vk, scan, LLKHF_INJECTED).unwrap();
            assert_eq!(
                (u32::from(event.vk_code()), u32::from(event.scan_code())),
                (vk, scan)
            );
            assert_eq!(RawKeyEvent::unpack(event.pack()), Ok(event));
        }
        // Как и для VK_PACKET, большой Unicode-код в scanCode отвергается.
        assert_eq!(
            RawKeyEvent::from_hook_fields(0xE7, 0x4E2D, LLKHF_INJECTED),
            Err(RawKeyError::ScanCodeOutOfRange)
        );
    }

    #[test]
    fn unpack_rejects_reserved_bits() {
        let valid = RawKeyEvent::from_hook_fields(0x41, 0x1E, 0).unwrap().pack();
        assert!(RawKeyEvent::unpack(valid).is_ok());
        for bit in 21..64 {
            assert_eq!(
                RawKeyEvent::unpack(valid | (1u64 << bit)),
                Err(RawKeyError::ReservedBits),
                "bit {bit}"
            );
        }
    }

    #[test]
    fn unpack_applies_validation_rules() {
        // Слот из нулей не превращается в событие.
        assert_eq!(RawKeyEvent::unpack(0), Err(RawKeyError::VkCodeOutOfRange));
        assert_eq!(
            RawKeyEvent::unpack(0xFF),
            Err(RawKeyError::VkCodeOutOfRange)
        );
        assert_eq!(
            RawKeyEvent::unpack(0x41 | BIT_LOWER_IL),
            Err(RawKeyError::LowerIlWithoutInjected)
        );
        // Зарезервированные биты проверяются раньше остальных.
        assert_eq!(
            RawKeyEvent::unpack(1u64 << 40),
            Err(RawKeyError::ReservedBits)
        );
    }

    #[test]
    fn queue_part_of_slot_can_be_masked_off() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_UP).unwrap();
        let slot = (0xDEAD_BEEFu64 << 32) | event.pack();
        assert_eq!(RawKeyEvent::unpack(slot), Err(RawKeyError::ReservedBits));
        assert_eq!(RawKeyEvent::unpack(slot & PAYLOAD_MASK), Ok(event));
    }

    #[test]
    fn pack_is_deterministic_and_event_is_copy() {
        let event = RawKeyEvent::from_hook_fields(0x10, 0x2A, LLKHF_ALTDOWN).unwrap();
        let copy = event;
        assert_eq!(event.pack(), copy.pack());
        assert_eq!(event, copy);
    }

    #[test]
    fn flags_debug_does_not_reveal_values() {
        let plain = RawKeyFlags::default();
        let all = flags(true, true, true, true);
        assert_eq!(format!("{plain:?}"), "RawKeyFlags(..)");
        assert_eq!(format!("{all:?}"), "RawKeyFlags(..)");
        let rendered = format!("{plain:?} {all:?}");
        assert!(!rendered.contains("true"));
        assert!(!rendered.contains("false"));
        assert!(!rendered.chars().any(|c| c.is_ascii_digit()));
    }

    #[test]
    fn debug_and_display_do_not_reveal_values() {
        let event = RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_UP | LLKHF_INJECTED).unwrap();
        assert_eq!(format!("{event:?}"), "RawKeyEvent(..)");
        for error in [
            RawKeyError::VkCodeOutOfRange,
            RawKeyError::ScanCodeOutOfRange,
            RawKeyError::UnknownFlagBits,
            RawKeyError::LowerIlWithoutInjected,
            RawKeyError::ReservedBits,
        ] {
            let rendered = format!("{error:?} {error}");
            assert!(!rendered.chars().any(|c| c.is_ascii_digit()), "{rendered}");
        }
    }
}
