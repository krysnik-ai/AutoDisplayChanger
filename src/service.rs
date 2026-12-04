//! Serial, application-lifetime background worker for automatic display profiles.
//! The owner must explicitly call `shutdown` and show its error if restoration fails.
use crate::profiles::{DisplayBackend, Mode, Rule};
use crate::watcher::{Watcher, WindowSource};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Error(String),
    Recovered,
}
type Answer = Sender<Result<(), String>>;
enum Command {
    Update {
        enabled: bool,
        rules: Vec<Rule>,
        response: Answer,
    },
    Manual {
        display: String,
        mode: Mode,
        response: Answer,
    },
    Confirm {
        keep: bool,
        response: Answer,
    },
    Shutdown {
        response: Answer,
        force: bool,
    },
}

/// Commands and polling share one thread: a restore cannot race a pending apply.
/// Runtime failures are sent as deduplicated events; no UI framework is required.
pub struct Service {
    commands: Sender<Command>,
    events: Receiver<Event>,
    worker: Option<JoinHandle<Result<(), String>>>,
}
impl Service {
    pub fn start<B, W>(
        backend: B,
        windows: W,
        poll: Duration,
        debounce: Duration,
    ) -> std::io::Result<Self>
    where
        B: DisplayBackend + Send + 'static,
        W: WindowSource + Send + 'static,
    {
        if poll.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "poll interval must be positive",
            ));
        }
        let (commands, incoming) = mpsc::channel();
        let (outgoing, events) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("autodisplaychanger-watcher".into())
            .spawn(move || {
                let mut watcher = Watcher::new(backend, windows, debounce);
                let mut last_error: Option<String> = None;
                let mut next_poll = Instant::now();
                loop {
                    let expiration = watcher.expire_preview(Instant::now());
                    if let Err(error) = &expiration {
                        notify(&outgoing, &mut last_error, Some(error));
                    }
                    let timeout = next_poll.saturating_duration_since(Instant::now());
                    match incoming.recv_timeout(timeout) {
                        Ok(Command::Update {
                            enabled,
                            rules,
                            response,
                        }) => {
                            let result = watcher
                                .update_rules(enabled, rules)
                                .map_err(|e| e.to_string());
                            if let Err(error) = &result {
                                notify(&outgoing, &mut last_error, Some(error));
                            }
                            let _ = response.send(result);
                            // Evaluate edited or removed rules without waiting a full polling interval.
                            next_poll = Instant::now();
                        }
                        Ok(Command::Manual {
                            display,
                            mode,
                            response,
                        }) => {
                            let _ = response.send(watcher.preview_manual(
                                &display,
                                &mode,
                                Instant::now() + Duration::from_secs(15),
                            ));
                        }
                        Ok(Command::Confirm { keep, response }) => {
                            let result = if keep {
                                watcher.confirm_preview(Instant::now())
                            } else {
                                watcher.restore_preview()
                            };
                            let _ = response.send(result);
                        }
                        Ok(Command::Shutdown { response, force }) => {
                            let result = watcher.shutdown().map_err(|e| e.to_string());
                            let _ = response.send(result.clone());
                            if force || result.is_ok() {
                                return result;
                            }
                            // Keep the baseline alive and retry in subsequent polls.
                            if let Err(error) = &result {
                                notify(&outgoing, &mut last_error, Some(error));
                            }
                            next_poll = Instant::now() + poll;
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            return watcher.shutdown().map_err(|e| e.to_string());
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let result = watcher.tick(Instant::now()).map_err(|e| e.to_string());
                            if expiration.is_ok() {
                                notify(&outgoing, &mut last_error, result.as_ref().err());
                            }
                            next_poll = Instant::now() + poll;
                        }
                    }
                }
            })?;
        Ok(Self {
            commands,
            events,
            worker: Some(worker),
        })
    }
    /// Returns immediately; the receiver reports validation or restoration failure.
    pub fn update(
        &self,
        enabled: bool,
        rules: Vec<Rule>,
    ) -> Result<Receiver<Result<(), String>>, String> {
        let (response, reply) = mpsc::channel();
        self.commands
            .send(Command::Update {
                enabled,
                rules,
                response,
            })
            .map_err(|_| "watcher has stopped".to_owned())?;
        Ok(reply)
    }
    pub fn apply_manual(
        &self,
        display: String,
        mode: Mode,
    ) -> Result<Receiver<Result<(), String>>, String> {
        let (response, reply) = mpsc::channel();
        self.commands
            .send(Command::Manual {
                display,
                mode,
                response,
            })
            .map_err(|_| "watcher has stopped".to_owned())?;
        Ok(reply)
    }
    pub fn confirm_manual(&self, keep: bool) -> Result<Receiver<Result<(), String>>, String> {
        let (response, reply) = mpsc::channel();
        self.commands
            .send(Command::Confirm { keep, response })
            .map_err(|_| "watcher has stopped".to_owned())?;
        Ok(reply)
    }
    pub fn try_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
    /// Attempts restoration and stops only on success. On failure the worker remains alive,
    /// retains the baseline, and retries; the UI should report the error and allow another try.
    pub fn shutdown(&mut self) -> Result<(), String> {
        if self.worker.is_none() {
            return Ok(());
        }
        let (response, reply) = mpsc::channel();
        self.commands
            .send(Command::Shutdown {
                response,
                force: false,
            })
            .map_err(|_| "watcher has stopped".to_owned())?;
        let result = reply
            .recv()
            .map_err(|_| "watcher stopped before replying".to_owned())?;
        if result.is_ok() {
            self.join()?;
        }
        result
    }
    fn join(&mut self) -> Result<(), String> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "watcher thread panicked".to_owned())?
        } else {
            Ok(())
        }
    }
}
#[cfg(windows)]
impl Service {
    /// Construct the worker with the real Windows window source and display backend.
    /// This does not start monitoring until `update` enables profiles.
    pub fn start_windows(poll: Duration, debounce: Duration) -> std::io::Result<Self> {
        Self::start(
            crate::windows_display::WindowsDisplayBackend,
            crate::watcher::WindowsWindowSource,
            poll,
            debounce,
        )
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if self.worker.is_none() {
            return;
        }
        let (response, reply) = mpsc::channel();
        let _ = self.commands.send(Command::Shutdown {
            response,
            force: true,
        });
        let result = reply
            .recv()
            .unwrap_or_else(|_| Err("watcher stopped before restoring".to_owned()));
        let joined = self.join();
        if let Err(error) = result.and(joined) {
            eprintln!("AutoDisplayChanger: failed to restore display: {error}");
        }
    }
}

fn notify(events: &Sender<Event>, last_error: &mut Option<String>, error: Option<&String>) {
    match error {
        Some(error) if last_error.as_ref() != Some(error) => {
            *last_error = Some(error.clone());
            let _ = events.send(Event::Error(error.clone()));
        }
        None if last_error.take().is_some() => {
            let _ = events.send(Event::Recovered);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{Executable, Mode, Window};
    use std::sync::{Arc, Mutex};

    struct FakeDisplay {
        current: Arc<Mutex<Mode>>,
        changes: Sender<Mode>,
        fail_restore: bool,
    }
    impl DisplayBackend for FakeDisplay {
        type Error = &'static str;
        fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
            self.current
                .lock()
                .map(|v| v.clone())
                .map_err(|_| "lock poisoned")
        }
        fn apply_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
            if self.fail_restore && mode.width == 1920 {
                return Err("restore failed");
            }
            *self.current.lock().map_err(|_| "lock poisoned")? = mode.clone();
            let _ = self.changes.send(mode.clone());
            Ok(())
        }
    }
    struct FakeWindows;
    impl WindowSource for FakeWindows {
        type Error = &'static str;
        fn windows(&mut self) -> Result<Vec<Window>, Self::Error> {
            Ok(vec![Window {
                executable: Executable::Path(r"C:\game.exe".into()),
                foreground: true,
            }])
        }
    }
    fn mode(width: u32) -> Mode {
        Mode {
            width,
            height: 1080,
            refresh_num: 60,
            refresh_den: 1,
        }
    }
    fn rule() -> Rule {
        Rule {
            executable: r"C:\game.exe".into(),
            display_id: "monitor".into(),
            mode: mode(1280),
            enabled: true,
        }
    }
    #[test]
    fn service_switches_and_restores_on_shutdown() -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel();
        let current = Arc::new(Mutex::new(mode(1920)));
        let display = FakeDisplay {
            current,
            changes: tx,
            fail_restore: false,
        };
        let mut service = Service::start(
            display,
            FakeWindows,
            Duration::from_millis(10),
            Duration::ZERO,
        )?;
        service
            .update(true, vec![rule()])?
            .recv_timeout(Duration::from_secs(2))??;
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, mode(1280));
        service.shutdown()?;
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, mode(1920));
        Ok(())
    }
    #[test]
    fn invalid_update_is_rejected_and_restore_errors_propagate(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = mpsc::channel();
        let display = FakeDisplay {
            current: Arc::new(Mutex::new(mode(1920))),
            changes: tx,
            fail_restore: true,
        };
        let mut service = Service::start(
            display,
            FakeWindows,
            Duration::from_millis(10),
            Duration::ZERO,
        )?;
        let bad = Rule {
            executable: "not-absolute".into(),
            ..rule()
        };
        assert!(service
            .update(true, vec![bad])?
            .recv_timeout(Duration::from_secs(2))?
            .is_err());
        service
            .update(true, vec![rule()])?
            .recv_timeout(Duration::from_secs(2))??;
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, mode(1280));
        assert!(service.shutdown().is_err());
        Ok(())
    }
}
