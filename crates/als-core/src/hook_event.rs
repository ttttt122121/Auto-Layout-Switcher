//! Чистое декодирование сырых полей `WH_KEYBOARD_LL` в [`RawKeyEvent`].
//!
//! Модуль не знает о Windows: ни типов, ни API, ни `unsafe`. Вызывающий код
//! (в будущем callback hook) передаёт четыре числа — `wParam` и три поля
//! `KBDLLHOOKSTRUCT`: `vkCode`, `scanCode`, `flags`. Поля `time` и
//! `dwExtraInfo` не принимаются и не читаются. Функция [`decode_hook_event`]
//! тотальна: для любых входных значений она возвращает решение, не паникует
//! и ничего не выделяет.
//!
//! # Решение
//!
//! [`HookDecision::Event`] — событие допустимо и согласовано с сообщением;
//! [`HookDecision::Lost`] — событие нельзя представить, и вызывающий код
//! обязан считать поток недостоверным (в очереди для этого есть
//! `Producer::mark_lost`). Тихого пропуска или «исправления» нет.
//!
//! # Правила
//!
//! Проверки выполняются в фиксированном порядке; причина — первая сработавшая.
//!
//! 1. `wParam` должен быть одним из четырёх сообщений: `WM_KEYDOWN`,
//!    `WM_KEYUP`, `WM_SYSKEYDOWN`, `WM_SYSKEYUP`; иначе
//!    [`LostReason::UnknownMessage`].
//! 2. `vkCode`, `scanCode` и `flags` проверяет существующая
//!    [`RawKeyEvent::from_hook_fields`] (проверка не дублируется): ошибки
//!    диапазонов и флагов соответствуют [`LostReason::InvalidVkCode`],
//!    [`LostReason::InvalidScanCode`], [`LostReason::InvalidFlags`].
//! 3. Направление сообщения должно совпадать с `LLKHF_UP`: `WM_KEYDOWN` и
//!    `WM_SYSKEYDOWN` — при сброшенном бите, `WM_KEYUP` и `WM_SYSKEYUP` — при
//!    установленном. Любое противоречие — [`LostReason::DirectionMismatch`].
//!
//! Различие `WM_KEY*` и `WM_SYSKEY*` в событие не входит (как и в
//! [`RawKeyEvent`]): оно проверяется только на допустимость и согласованность
//! направления.
//!
//! # Что остаётся представимым
//!
//! `VK_PACKET` (`0xE7`) и `VK_PROCESSKEY` (`0xE5`) здесь не отбрасываются:
//! они остаются обычными событиями (с оговорками из документации
//! `raw_key`). Флаги injected и lower-IL injected сохраняются как есть, не
//! интерпретируются и не очищаются.
//!
//! # Приватность
//!
//! [`LostReason`] — перечисление без данных, `Debug` [`HookDecision`] не
//! раскрывает событие (`RawKeyEvent` скрывает все поля).

use crate::raw_key::{RawKeyError, RawKeyEvent, LLKHF_UP};

/// `WM_KEYDOWN`.
pub const WM_KEYDOWN: u64 = 0x0100;
/// `WM_KEYUP`.
pub const WM_KEYUP: u64 = 0x0101;
/// `WM_SYSKEYDOWN`.
pub const WM_SYSKEYDOWN: u64 = 0x0104;
/// `WM_SYSKEYUP`.
pub const WM_SYSKEYUP: u64 = 0x0105;

/// Причина, по которой событие нельзя представить. Данных не содержит.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostReason {
    /// `wParam` не является ни одним из четырёх поддерживаемых сообщений.
    UnknownMessage,
    /// Направление сообщения противоречит `LLKHF_UP`.
    DirectionMismatch,
    /// `vkCode` вне `1..=254`.
    InvalidVkCode,
    /// `scanCode` больше `0xFF`.
    InvalidScanCode,
    /// Неизвестные или зарезервированные биты `flags` либо недопустимая
    /// комбинация флагов (`LOWER_IL_INJECTED` без `INJECTED`).
    InvalidFlags,
}

impl LostReason {
    /// Число причин.
    pub const COUNT: usize = 5;

    /// Все причины в порядке [`LostReason::index`].
    pub const ALL: [LostReason; Self::COUNT] = [
        Self::UnknownMessage,
        Self::DirectionMismatch,
        Self::InvalidVkCode,
        Self::InvalidScanCode,
        Self::InvalidFlags,
    ];

    /// Стабильный индекс `0..COUNT` (для массивов счётчиков).
    pub const fn index(self) -> usize {
        match self {
            Self::UnknownMessage => 0,
            Self::DirectionMismatch => 1,
            Self::InvalidVkCode => 2,
            Self::InvalidScanCode => 3,
            Self::InvalidFlags => 4,
        }
    }
}

impl From<RawKeyError> for LostReason {
    /// Полное отображение ошибок создания события в причины потери.
    ///
    /// `ReservedBits` возникает только при распаковке слота и из
    /// [`RawKeyEvent::from_hook_fields`] недостижима; для тотальности она
    /// отнесена к `InvalidFlags`.
    fn from(error: RawKeyError) -> Self {
        match error {
            RawKeyError::VkCodeOutOfRange => Self::InvalidVkCode,
            RawKeyError::ScanCodeOutOfRange => Self::InvalidScanCode,
            RawKeyError::UnknownFlagBits
            | RawKeyError::LowerIlWithoutInjected
            | RawKeyError::ReservedBits => Self::InvalidFlags,
        }
    }
}

/// Результат декодирования одного события hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDecision {
    /// Допустимое событие.
    Event(RawKeyEvent),
    /// Событие нельзя представить: поток недостоверен.
    Lost(LostReason),
}

/// Декодирует сырые значения hook-события.
///
/// Тотальная чистая функция: не паникует ни при каких аргументах. Порядок
/// проверок и их смысл описаны в документации модуля.
pub fn decode_hook_event(w_param: u64, vk_code: u32, scan_code: u32, flags: u32) -> HookDecision {
    let message_is_up = match w_param {
        WM_KEYDOWN | WM_SYSKEYDOWN => false,
        WM_KEYUP | WM_SYSKEYUP => true,
        _ => return HookDecision::Lost(LostReason::UnknownMessage),
    };
    let event = match RawKeyEvent::from_hook_fields(vk_code, scan_code, flags) {
        Ok(event) => event,
        Err(error) => return HookDecision::Lost(LostReason::from(error)),
    };
    // Направление события берётся `RawKeyEvent` только из `LLKHF_UP`; здесь оно
    // сверяется с сообщением. Проверка бита напрямую дополнительно страхует от
    // будущего изменения правил `RawKeyEvent`.
    let flags_is_up = flags & LLKHF_UP != 0;
    if message_is_up != flags_is_up || message_is_up != event.is_key_up() {
        return HookDecision::Lost(LostReason::DirectionMismatch);
    }
    HookDecision::Event(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw_key::{
        KeyTransition, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    };

    const DOWN_MESSAGES: [u64; 2] = [WM_KEYDOWN, WM_SYSKEYDOWN];
    const UP_MESSAGES: [u64; 2] = [WM_KEYUP, WM_SYSKEYUP];
    const ALL_MESSAGES: [u64; 4] = [WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP];

    fn lost(decision: HookDecision) -> LostReason {
        match decision {
            HookDecision::Lost(reason) => reason,
            HookDecision::Event(_) => panic!("ожидалась потеря"),
        }
    }

    fn event(decision: HookDecision) -> RawKeyEvent {
        match decision {
            HookDecision::Event(event) => event,
            HookDecision::Lost(_) => panic!("ожидалось событие"),
        }
    }

    #[test]
    fn message_constants_have_documented_values() {
        assert_eq!(WM_KEYDOWN, 0x0100);
        assert_eq!(WM_KEYUP, 0x0101);
        assert_eq!(WM_SYSKEYDOWN, 0x0104);
        assert_eq!(WM_SYSKEYUP, 0x0105);
    }

    #[test]
    fn all_four_down_and_up_messages_decode() {
        for message in DOWN_MESSAGES {
            let e = event(decode_hook_event(message, 0x41, 0x1E, 0));
            assert_eq!(e.transition(), KeyTransition::Down);
            assert_eq!(e.vk_code(), 0x41);
            assert_eq!(e.scan_code(), 0x1E);
        }
        for message in UP_MESSAGES {
            let e = event(decode_hook_event(message, 0x41, 0x1E, LLKHF_UP));
            assert_eq!(e.transition(), KeyTransition::Up);
            assert_eq!(e.vk_code(), 0x41);
            assert_eq!(e.scan_code(), 0x1E);
        }
    }

    #[test]
    fn decoding_equals_from_hook_fields_for_consistent_input() {
        for message in ALL_MESSAGES {
            let up = UP_MESSAGES.contains(&message);
            let flags = LLKHF_EXTENDED | LLKHF_ALTDOWN | if up { LLKHF_UP } else { 0 };
            let expected = RawKeyEvent::from_hook_fields(0xA5, 0x38, flags).unwrap();
            assert_eq!(
                decode_hook_event(message, 0xA5, 0x38, flags),
                HookDecision::Event(expected)
            );
        }
    }

    #[test]
    fn down_message_with_up_flag_is_lost() {
        for message in DOWN_MESSAGES {
            assert_eq!(
                lost(decode_hook_event(message, 0x41, 0x1E, LLKHF_UP)),
                LostReason::DirectionMismatch
            );
        }
    }

    #[test]
    fn up_message_without_up_flag_is_lost() {
        for message in UP_MESSAGES {
            assert_eq!(
                lost(decode_hook_event(message, 0x41, 0x1E, 0)),
                LostReason::DirectionMismatch
            );
            // Другие флаги не заменяют LLKHF_UP.
            assert_eq!(
                lost(decode_hook_event(
                    message,
                    0x41,
                    0x1E,
                    LLKHF_EXTENDED | LLKHF_ALTDOWN | LLKHF_INJECTED
                )),
                LostReason::DirectionMismatch
            );
        }
    }

    #[test]
    fn unknown_wparam_is_lost() {
        for message in [
            0u64,
            1,
            0x00FF,
            0x0102, // WM_CHAR
            0x0103, // WM_DEADCHAR
            0x0106, // WM_SYSCHAR
            0x0107, // WM_SYSDEADCHAR
            0x0200, // WM_MOUSEMOVE
            0x1_0000_0100,
            u64::MAX,
        ] {
            assert_eq!(
                lost(decode_hook_event(message, 0x41, 0x1E, 0)),
                LostReason::UnknownMessage,
                "wParam {message:#x}"
            );
        }
    }

    #[test]
    fn unknown_wparam_wins_over_invalid_fields() {
        assert_eq!(
            lost(decode_hook_event(0x1234, 0, 0xFFFF, u32::MAX)),
            LostReason::UnknownMessage
        );
    }

    #[test]
    fn invalid_fields_are_lost_with_mapped_reason() {
        for message in ALL_MESSAGES {
            let up = if UP_MESSAGES.contains(&message) {
                LLKHF_UP
            } else {
                0
            };
            assert_eq!(
                lost(decode_hook_event(message, 0, 0x1E, up)),
                LostReason::InvalidVkCode
            );
            assert_eq!(
                lost(decode_hook_event(message, 0xFF, 0x1E, up)),
                LostReason::InvalidVkCode
            );
            assert_eq!(
                lost(decode_hook_event(message, 0x100, 0x1E, up)),
                LostReason::InvalidVkCode
            );
            assert_eq!(
                lost(decode_hook_event(message, u32::MAX, 0x1E, up)),
                LostReason::InvalidVkCode
            );
            assert_eq!(
                lost(decode_hook_event(message, 0x41, 0x100, up)),
                LostReason::InvalidScanCode
            );
            assert_eq!(
                lost(decode_hook_event(message, 0x41, u32::MAX, up)),
                LostReason::InvalidScanCode
            );
            for bad_flags in [0x04u32, 0x08, 0x40, 0x100, 0x8000_0000] {
                assert_eq!(
                    lost(decode_hook_event(message, 0x41, 0x1E, up | bad_flags)),
                    LostReason::InvalidFlags,
                    "flags {bad_flags:#x}"
                );
            }
            // LOWER_IL_INJECTED без INJECTED.
            assert_eq!(
                lost(decode_hook_event(
                    message,
                    0x41,
                    0x1E,
                    up | LLKHF_LOWER_IL_INJECTED
                )),
                LostReason::InvalidFlags
            );
        }
    }

    #[test]
    fn field_error_precedence_matches_raw_key_event() {
        // vkCode раньше scanCode, scanCode раньше флагов.
        assert_eq!(
            lost(decode_hook_event(WM_KEYDOWN, 0, 0x200, 0x04)),
            LostReason::InvalidVkCode
        );
        assert_eq!(
            lost(decode_hook_event(WM_KEYDOWN, 0x41, 0x200, 0x04)),
            LostReason::InvalidScanCode
        );
        // Ошибка полей приоритетнее несогласованного направления.
        assert_eq!(
            lost(decode_hook_event(WM_KEYDOWN, 0x41, 0x1E, LLKHF_UP | 0x04)),
            LostReason::InvalidFlags
        );
    }

    #[test]
    fn packet_and_processkey_stay_representable() {
        for vk in [0xE7u32, 0xE5] {
            for message in ALL_MESSAGES {
                let up = if UP_MESSAGES.contains(&message) {
                    LLKHF_UP
                } else {
                    0
                };
                let e = event(decode_hook_event(message, vk, 0x1E, up));
                assert_eq!(u32::from(e.vk_code()), vk);
            }
        }
        // Код Unicode в scanCode, не помещающийся в модель, — потеря.
        assert_eq!(
            lost(decode_hook_event(WM_KEYDOWN, 0xE7, 0x4E2D, 0)),
            LostReason::InvalidScanCode
        );
    }

    #[test]
    fn injected_flags_are_preserved_as_is() {
        let down = event(decode_hook_event(WM_KEYDOWN, 0x41, 0x1E, LLKHF_INJECTED));
        assert!(down.flags().injected);
        assert!(!down.flags().lower_il_injected);

        let lower = event(decode_hook_event(
            WM_KEYUP,
            0x41,
            0x1E,
            LLKHF_UP | LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED,
        ));
        assert!(lower.flags().injected);
        assert!(lower.flags().lower_il_injected);
        assert_eq!(lower.transition(), KeyTransition::Up);

        // Ничего не «очищается»: injected и extended/alt-down одновременно.
        let all = event(decode_hook_event(
            WM_SYSKEYDOWN,
            0xA4,
            0x38,
            LLKHF_INJECTED | LLKHF_EXTENDED | LLKHF_ALTDOWN,
        ));
        assert_eq!(
            all,
            RawKeyEvent::from_hook_fields(
                0xA4,
                0x38,
                LLKHF_INJECTED | LLKHF_EXTENDED | LLKHF_ALTDOWN
            )
            .unwrap()
        );
    }

    #[test]
    fn decoded_event_round_trips_through_pack() {
        let e = event(decode_hook_event(
            WM_SYSKEYUP,
            0x12,
            0x38,
            LLKHF_UP | LLKHF_ALTDOWN,
        ));
        assert_eq!(RawKeyEvent::unpack(e.pack()), Ok(e));
    }

    /// Независимый эталон: правила, записанные заново, без вызова декодера.
    fn oracle_is_valid(w_param: u64, vk: u32, scan: u32, flags: u32) -> bool {
        const KNOWN: u32 = 0x01 | 0x02 | 0x10 | 0x20 | 0x80;
        let up_message = match w_param {
            0x0100 | 0x0104 => false,
            0x0101 | 0x0105 => true,
            _ => return false,
        };
        (1..=254).contains(&vk)
            && scan <= 0xFF
            && flags & !KNOWN == 0
            && !(flags & 0x02 != 0 && flags & 0x10 == 0)
            && up_message == (flags & 0x80 != 0)
    }

    #[test]
    fn exhaustive_sweep_never_panics_and_matches_oracle() {
        let messages = [
            0u64,
            WM_KEYDOWN,
            WM_KEYUP,
            0x0102,
            WM_SYSKEYDOWN,
            WM_SYSKEYUP,
            u64::MAX,
        ];
        let scans = [0u32, 1, 0x1E, 0xFF, 0x100, 0xFFFF, u32::MAX];
        let mut flag_sets: Vec<u32> = (0..=0x1FF).collect();
        flag_sets.extend([0x8000_0000, 0xFFFF_FF00, u32::MAX]);
        let mut events = 0usize;
        for &message in &messages {
            for vk in 0..=300u32 {
                for &scan in &scans {
                    for &flags in &flag_sets {
                        let decision = decode_hook_event(message, vk, scan, flags);
                        let valid = oracle_is_valid(message, vk, scan, flags);
                        match decision {
                            HookDecision::Event(e) => {
                                assert!(valid, "{message:#x} {vk:#x} {scan:#x} {flags:#x}");
                                events += 1;
                                assert_eq!(u32::from(e.vk_code()), vk);
                                assert_eq!(u32::from(e.scan_code()), scan);
                                assert_eq!(e.is_key_up(), flags & LLKHF_UP != 0);
                            }
                            HookDecision::Lost(_) => {
                                assert!(!valid, "{message:#x} {vk:#x} {scan:#x} {flags:#x}");
                            }
                        }
                    }
                }
            }
        }
        assert!(events > 0);
    }

    #[test]
    fn extreme_vk_values_never_panic() {
        for vk in [0u32, 1, 254, 255, 256, 0xFFFF, 0x8000_0000, u32::MAX] {
            for message in ALL_MESSAGES {
                let _ = decode_hook_event(message, vk, 0, 0);
                let _ = decode_hook_event(message, vk, 0, LLKHF_UP);
            }
        }
    }

    #[test]
    fn lost_reason_indices_are_dense_and_stable() {
        assert_eq!(LostReason::ALL.len(), LostReason::COUNT);
        for (i, reason) in LostReason::ALL.iter().enumerate() {
            assert_eq!(reason.index(), i);
        }
    }

    #[test]
    fn every_raw_key_error_maps_to_a_reason() {
        assert_eq!(
            LostReason::from(RawKeyError::VkCodeOutOfRange),
            LostReason::InvalidVkCode
        );
        assert_eq!(
            LostReason::from(RawKeyError::ScanCodeOutOfRange),
            LostReason::InvalidScanCode
        );
        for error in [
            RawKeyError::UnknownFlagBits,
            RawKeyError::LowerIlWithoutInjected,
            RawKeyError::ReservedBits,
        ] {
            assert_eq!(LostReason::from(error), LostReason::InvalidFlags);
        }
    }

    #[test]
    fn debug_of_decision_hides_event_data() {
        let decision = decode_hook_event(WM_KEYDOWN, 0x41, 0x1E, LLKHF_INJECTED);
        let text = format!("{decision:?}");
        assert_eq!(text, "Event(RawKeyEvent(..))");
        assert_eq!(
            format!("{:?}", HookDecision::Lost(LostReason::UnknownMessage)),
            "Lost(UnknownMessage)"
        );
    }
}
