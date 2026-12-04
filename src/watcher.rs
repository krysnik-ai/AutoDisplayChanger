//! UI-independent coordinator. The application must schedule `tick` and call `shutdown` on exit.
use crate::profiles::{
    select_rule, validate_rules, DisplayBackend, Engine, Mode, Rule, TransitionError, Window,
};
use std::fmt;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct WindowSnapshot {
    pub windows: Vec<Window>,
    /// False if at least one visible window process could not be identified.
    pub complete: bool,
}
pub trait WindowSource {
    type Error: fmt::Display;
    fn windows(&mut self) -> Result<WindowSnapshot, Self::Error>;
}

#[derive(Debug)]
pub enum WatchError<D, W> {
    Display(TransitionError<D>),
    Windows(W),
    InvalidRules(&'static str),
    IncompleteWindows,
}
impl<D: fmt::Display, W: fmt::Display> fmt::Display for WatchError<D, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Display(e) => write!(f, "{e}"),
            Self::Windows(e) => write!(f, "window enumeration failed: {e}"),
            Self::InvalidRules(e) => write!(f, "invalid profiles: {e}"),
            Self::IncompleteWindows => write!(
                f,
                "Не удалось определить процессы некоторых окон; исходный режим сохранён"
            ),
        }
    }
}

pub struct Watcher<B: DisplayBackend, W: WindowSource> {
    engine: Engine<B>,
    windows: W,
    enabled: bool,
    rules: Vec<Rule>,
}
impl<B: DisplayBackend, W: WindowSource> Watcher<B, W> {
    pub fn new(backend: B, windows: W, debounce: Duration) -> Self {
        Self {
            engine: Engine::new(backend, debounce),
            windows,
            enabled: false,
            rules: Vec::new(),
        }
    }
    pub fn update_rules(
        &mut self,
        enabled: bool,
        rules: Vec<Rule>,
    ) -> Result<(), WatchError<B::Error, W::Error>> {
        validate_rules(&rules).map_err(WatchError::InvalidRules)?;
        self.enabled = enabled;
        self.rules = rules;
        if !enabled || !self.rules.iter().any(|rule| rule.enabled) {
            self.engine.restore_all().map_err(WatchError::Display)?;
        }
        Ok(())
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), WatchError<B::Error, W::Error>> {
        if !self.enabled || !self.rules.iter().any(|rule| rule.enabled) {
            return self.engine.restore_all().map_err(WatchError::Display);
        }
        let snapshot = self.windows.windows().map_err(WatchError::Windows)?;
        let active = self.engine.active().map(|r| r.executable.as_str());
        let rule = select_rule(&self.rules, &snapshot.windows, active);
        if rule.is_none() && !snapshot.complete {
            // An unknown visible process could be tracked; never treat this as all windows closed.
            return Err(WatchError::IncompleteWindows);
        }
        self.engine.observe(rule, now).map_err(WatchError::Display)
    }
    /// Manual changes are immediate and permanent; no preview or rollback timer.
    /// Do not compete with an enabled automatic profile or outstanding restoration.
    pub fn apply_manual(&mut self, display: &str, mode: &Mode) -> Result<(), String> {
        if self.enabled || self.engine.pending_restores() != 0 {
            return Err(
                "Сначала отключите автопереключение и дождитесь восстановления режима".into(),
            );
        }
        if display.trim().is_empty() || !mode.valid() {
            return Err("Недопустимый дисплей или режим".into());
        }
        let backend = self.engine.backend_mut();
        let original = backend.current_mode(display).map_err(|e| e.to_string())?;
        if let Err(error) = backend.apply_mode(display, mode) {
            return match backend.apply_mode(display, &original) {
                Ok(()) => Err(format!("Не удалось применить режим: {error}; выполнена попытка восстановления")),
                Err(restore) => Err(format!("Не удалось применить режим: {error}; восстановление тоже не удалось: {restore}")),
            };
        }
        Ok(())
    }
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.enabled = false;
        self.engine.restore_all().map_err(|e| e.to_string())
    }
    pub fn engine(&self) -> &Engine<B> {
        &self.engine
    }
}

#[cfg(windows)]
pub struct WindowsWindowSource;
#[cfg(windows)]
impl WindowSource for WindowsWindowSource {
    type Error = windows::core::Error;
    fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
        crate::windows_watcher::visible_windows()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{Executable, Mode};
    use std::collections::VecDeque;

    struct Display {
        mode: Mode,
        changes: usize,
    }
    impl DisplayBackend for Display {
        type Error = &'static str;
        fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
            Ok(self.mode.clone())
        }
        fn apply_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
            self.mode = mode.clone();
            self.changes += 1;
            Ok(())
        }
    }
    struct Source(VecDeque<Result<Vec<Window>, &'static str>>);
    impl WindowSource for Source {
        type Error = &'static str;
        fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
            self.0
                .pop_front()
                .unwrap_or(Err("no snapshot"))
                .map(|windows| WindowSnapshot {
                    windows,
                    complete: true,
                })
        }
    }
    fn mode(width: u32) -> Mode {
        Mode {
            width,
            height: 720,
            refresh_num: 60,
            refresh_den: 1,
        }
    }
    #[test]
    fn enumeration_error_never_means_all_windows_closed() {
        let before = mode(1920);
        let wanted = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".to_owned()),
            foreground: true,
        };
        let source = Source(VecDeque::from([
            Ok(vec![window]),
            Err("access failure"),
            Ok(vec![]),
        ]));
        let mut watcher = Watcher::new(
            Display {
                mode: before.clone(),
                changes: 0,
            },
            source,
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: wanted.clone(),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, wanted);
        assert!(watcher.tick(Instant::now()).is_err());
        assert_eq!(watcher.engine().backend().mode, wanted);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, before);
        assert_eq!(watcher.engine().backend().changes, 2);
    }
    #[test]
    fn manual_change_requires_disabled_watcher_and_becomes_new_baseline() {
        let original = mode(1920);
        let manual = mode(1600);
        let game = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: game.clone(),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.apply_manual("screen", &manual).is_err());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(false, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
        assert!(watcher.apply_manual("screen", &manual).is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
        assert!(watcher.shutdown().is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
    }
    #[test]
    fn incomplete_enumeration_still_applies_known_matches_and_never_restores_on_unknown() {
        struct Partial(VecDeque<WindowSnapshot>);
        impl WindowSource for Partial {
            type Error = &'static str;
            fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
                self.0.pop_front().ok_or("missing snapshot")
            }
        }
        let original = mode(1920);
        let desired = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Partial(VecDeque::from([
                WindowSnapshot {
                    windows: vec![window],
                    complete: false,
                },
                WindowSnapshot {
                    windows: vec![],
                    complete: false,
                },
                WindowSnapshot {
                    windows: vec![],
                    complete: true,
                },
            ])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: desired.clone(),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, desired);
        assert!(watcher.tick(Instant::now()).is_err());
        assert_eq!(watcher.engine().backend().mode, desired);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
    }
    #[test]
    fn removing_last_enabled_rule_restores_without_window_enumeration() {
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(true, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn global_disable_restores_immediately() {
        let original = mode(1920);
        let game = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: game,
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(false, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
    }
}
