//! UI-independent coordinator. The application must schedule `tick` and call `shutdown` on exit.
use crate::profiles::{
    select_rule, validate_rules, DisplayBackend, Engine, Mode, Rule, TransitionError, Window,
};
use std::fmt;
use std::time::{Duration, Instant};

pub trait WindowSource {
    type Error: fmt::Display;
    fn windows(&mut self) -> Result<Vec<Window>, Self::Error>;
}

#[derive(Debug)]
pub enum WatchError<D, W> {
    Display(TransitionError<D>),
    Windows(W),
    InvalidRules(&'static str),
}
impl<D: fmt::Display, W: fmt::Display> fmt::Display for WatchError<D, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Display(e) => write!(f, "{e}"),
            Self::Windows(e) => write!(f, "window enumeration failed: {e}"),
            Self::InvalidRules(e) => write!(f, "invalid profiles: {e}"),
        }
    }
}

pub struct Watcher<B: DisplayBackend, W: WindowSource> {
    engine: Engine<B>,
    windows: W,
    enabled: bool,
    rules: Vec<Rule>,
    preview: Option<(String, Mode, Instant)>,
}
impl<B: DisplayBackend, W: WindowSource> Watcher<B, W> {
    pub fn new(backend: B, windows: W, debounce: Duration) -> Self {
        Self {
            engine: Engine::new(backend, debounce),
            windows,
            enabled: false,
            rules: Vec::new(),
            preview: None,
        }
    }
    pub fn update_rules(
        &mut self,
        enabled: bool,
        rules: Vec<Rule>,
    ) -> Result<(), WatchError<B::Error, W::Error>> {
        validate_rules(&rules).map_err(WatchError::InvalidRules)?;
        if self.preview.is_some() {
            return Err(WatchError::InvalidRules("manual preview is pending"));
        }
        self.enabled = enabled;
        self.rules = rules;
        if !enabled {
            self.engine.restore_all().map_err(WatchError::Display)?;
        }
        Ok(())
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), WatchError<B::Error, W::Error>> {
        if !self.enabled {
            return self.engine.restore_all().map_err(WatchError::Display);
        }
        let windows = self.windows.windows().map_err(WatchError::Windows)?;
        let active = self.engine.active().map(|r| r.executable.as_str());
        let rule = select_rule(&self.rules, &windows, active);
        self.engine.observe(rule, now).map_err(WatchError::Display)
    }
    /// Save the baseline before applying: drivers can change the mode even when reporting failure.
    pub fn preview_manual(
        &mut self,
        display: &str,
        mode: &Mode,
        deadline: Instant,
    ) -> Result<(), String> {
        if self.enabled || self.engine.pending_restores() != 0 || self.preview.is_some() {
            return Err(
                "disable automatic profiles and wait for restoration before changing the mode"
                    .into(),
            );
        }
        if display.trim().is_empty() || !mode.valid() {
            return Err("invalid display or mode".into());
        }
        let old = self
            .engine
            .backend_mut()
            .current_mode(display)
            .map_err(|e| e.to_string())?;
        if !old.valid() {
            return Err("invalid current mode".into());
        }
        self.preview = Some((display.to_owned(), old, deadline));
        match self.engine.backend_mut().apply_mode(display, mode) {
            Ok(()) => Ok(()),
            Err(error) => {
                let text = error.to_string();
                let restore = self.restore_preview();
                match restore {
                    Ok(()) => Err(text),
                    Err(e) => Err(format!("{text}; restore failed: {e}")),
                }
            }
        }
    }
    pub fn restore_preview(&mut self) -> Result<(), String> {
        if let Some((display, mode, _)) = self.preview.as_ref() {
            let current = self
                .engine
                .backend_mut()
                .current_mode(display)
                .map_err(|e| e.to_string())?;
            if !current.equivalent(mode) {
                self.engine
                    .backend_mut()
                    .apply_mode(display, mode)
                    .map_err(|e| e.to_string())?;
            }
            self.preview = None;
        }
        Ok(())
    }
    pub fn expire_preview(&mut self, now: Instant) -> Result<(), String> {
        if self
            .preview
            .as_ref()
            .is_some_and(|(_, _, deadline)| now >= *deadline)
        {
            self.restore_preview()?;
        }
        Ok(())
    }
    pub fn confirm_preview(&mut self, now: Instant) -> Result<(), String> {
        self.expire_preview(now)?;
        if self.preview.take().is_none() {
            return Err("preview expired or is not active".into());
        }
        Ok(())
    }
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.enabled = false;
        self.restore_preview()?;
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
    fn windows(&mut self) -> Result<Vec<Window>, Self::Error> {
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
        fn windows(&mut self) -> Result<Vec<Window>, Self::Error> {
            self.0.pop_front().unwrap_or(Err("no snapshot"))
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
        assert!(watcher
            .preview_manual("screen", &manual, Instant::now() + Duration::from_secs(5))
            .is_err());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(false, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
        assert!(watcher
            .preview_manual("screen", &manual, Instant::now() + Duration::from_secs(5))
            .is_ok());
        assert!(watcher.confirm_preview(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
        assert!(watcher.shutdown().is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
    }
    #[test]
    fn preview_timeout_and_late_confirmation_restore_original() {
        let original = mode(1920);
        let manual = mode(1280);
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Source(VecDeque::new()),
            Duration::ZERO,
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        assert!(watcher.preview_manual("screen", &manual, deadline).is_ok());
        assert!(watcher.update_rules(true, vec![]).is_err());
        assert!(watcher
            .expire_preview(deadline - Duration::from_millis(1))
            .is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
        assert!(watcher.confirm_preview(deadline).is_err());
        assert_eq!(watcher.engine().backend().mode, original);
    }
    #[test]
    fn pending_preview_is_rolled_back_on_shutdown() {
        let original = mode(1920);
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Source(VecDeque::new()),
            Duration::ZERO,
        );
        assert!(watcher
            .preview_manual(
                "screen",
                &mode(1280),
                Instant::now() + Duration::from_secs(15)
            )
            .is_ok());
        assert!(watcher.shutdown().is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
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
