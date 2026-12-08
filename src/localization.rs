//! UI language selection and embedded translations. English is the safe fallback.
//! The catalog is data, not format strings: interpolated values are added by callers.
use serde::{Deserialize, Serialize};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Auto,
    Ru,
    En,
    Zh,
    It,
    Fr,
}

impl Language {
    pub const OPTIONS: [Self; 6] = [Self::Auto, Self::Ru, Self::En, Self::Zh, Self::It, Self::Fr];
    /// Match the primary language of the Windows UI LANGID; unknown languages use English.
    pub fn from_windows_langid(langid: u16) -> Self {
        match langid & 0x03ff {
            0x19 => Self::Ru,
            0x09 => Self::En,
            0x04 => Self::Zh,
            0x10 => Self::It,
            0x0c => Self::Fr,
            _ => Self::En,
        }
    }
    pub fn resolve(self, system: Self) -> Self {
        if self == Self::Auto {
            if system == Self::Auto {
                Self::En
            } else {
                system
            }
        } else {
            self
        }
    }
    fn column(self) -> usize {
        match self {
            Self::Ru => 0,
            Self::En | Self::Auto => 1,
            Self::Zh => 2,
            Self::It => 3,
            Self::Fr => 4,
        }
    }
}

thread_local! { static ACTIVE: Cell<Language> = const { Cell::new(Language::En) }; }
/// The GUI thread owns the UI and its translation setting; worker errors are translated there.
pub fn set_active(language: Language) {
    ACTIVE.with(|l| l.set(language));
}
pub fn active() -> Language {
    ACTIVE.with(Cell::get)
}

pub fn text(source: &str) -> String {
    let key = source.replace('\n', "\\n");
    let col = active().column();
    for line in include_str!("catalog.tsv").lines() {
        let mut fields = line.split('\t');
        if fields.next() == Some(key.as_str()) {
            if col == 0 {
                return source.to_owned();
            }
            if let Some(value) = fields.nth(col - 1) {
                return value.replace("\\n", "\n");
            }
        }
    }
    source.to_owned()
}

/// Translate messages produced by our own workers, without rewriting paths or OS error text.
pub fn diagnostic(source: &str) -> String {
    if let Some(rest) = source.strip_prefix("display operation failed: ") {
        return format!(
            "{}: {}",
            text("Ошибка изменения режима дисплея"),
            diagnostic(rest)
        );
    }
    if let Some(rest) = source.strip_prefix("window enumeration failed: ") {
        return format!("{}: {rest}", text("Не удалось проверить окна"));
    }
    if source == "Mode not currently reported by DXGI" {
        return text("Режим не найден в списке DXGI");
    }
    if source == "Display is no longer connected" {
        return text("Дисплей больше не подключён");
    }
    if let Some(rest) = source.strip_prefix("Не удалось применить режим: ") {
        if let Some((reason, suffix)) = rest.split_once("; выполнена попытка восстановления")
        {
            return format!(
                "{}: {}; {}{}",
                text("Не удалось применить режим"),
                diagnostic(reason),
                text("выполнена попытка восстановления"),
                suffix
            );
        }
        if let Some((reason, restore)) = rest.split_once("; восстановление тоже не удалось: ")
        {
            return format!(
                "{}: {}; {}: {}",
                text("Не удалось применить режим"),
                diagnostic(reason),
                text("восстановление тоже не удалось"),
                diagnostic(restore)
            );
        }
    }
    text(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ui_language_detection_and_explicit_override() {
        assert_eq!(Language::from_windows_langid(0x0419), Language::Ru);
        assert_eq!(Language::from_windows_langid(0x0804), Language::Zh);
        assert_eq!(Language::from_windows_langid(0x040c), Language::Fr);
        assert_eq!(Language::from_windows_langid(0x0410), Language::It);
        assert_eq!(Language::from_windows_langid(0x0411), Language::En);
        assert_eq!(Language::Auto.resolve(Language::Zh), Language::Zh);
        assert_eq!(Language::It.resolve(Language::Zh), Language::It);
    }
    #[test]
    fn catalog_is_complete_and_has_no_duplicate_keys() {
        let mut keys = std::collections::HashSet::new();
        for row in include_str!("catalog.tsv").lines() {
            let fields: Vec<_> = row.split('\t').collect();
            assert_eq!(fields.len(), 5, "invalid row {row}");
            assert!(fields.iter().all(|s| !s.is_empty()));
            assert!(keys.insert(fields[0]), "duplicate key {}", fields[0]);
        }
        set_active(Language::Zh);
        assert_eq!(text("Настройки"), "设置");
        assert_eq!(text("unknown"), "unknown");
        assert!(text(
            "Сочетание: нажмите кнопку, затем клавиши.\nEsc — отмена, Backspace — удалить."
        )
        .contains('\n'));
        assert!(text("ABOUT").contains("Modified versions are not endorsed by Jonathan R. Miller"));
        assert_eq!(
            diagnostic("display operation failed: Mode not currently reported by DXGI"),
            "显示操作失败: DXGI 当前未列出该模式"
        );
    }
}
