//! The diagnostic log, `hyprv.log` beside `settings.json`. Follows the logging setting live.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::settings::Settings;

static SINK: OnceLock<Sink> = OnceLock::new();

struct Sink {
    enabled: Arc<AtomicBool>,
    path: PathBuf,
    /// Opened by the first line written, so a disabled log never touches the disk.
    file: Mutex<Option<File>>,
}

impl Sink {
    fn new(settings: &Settings) -> Self {
        Self {
            enabled: settings.logging_flag(),
            path: settings.file_path().with_file_name("hyprv.log"),
            file: Mutex::new(None),
        }
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn write(&self, message: fmt::Arguments) {
        // Formatted before locking: an argument's Display may itself log.
        let message = message.to_string();
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if file.is_none() {
            // Denying other writers keeps a second instance from truncating this log.
            *file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&self.path)
                .ok();
        }
        if let Some(file) = file.as_mut() {
            let now = unsafe { GetLocalTime() };
            let line = format!(
                "[{:02}:{:02}:{:02}.{:03}] {message}\r\n",
                now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
            );
            // A log that cannot be written has nowhere to say so.
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Call once at startup. Lines logged earlier are dropped.
pub fn init(settings: &Settings) {
    SINK.get_or_init(|| Sink::new(settings));
    if let Some(warning) = settings.load_warning() {
        crate::log!("[settings] {warning}");
    }
}

pub fn enabled() -> bool {
    SINK.get().is_some_and(Sink::enabled)
}

/// Use [`log!`](crate::log!), which skips formatting while the log is off.
pub fn write(message: fmt::Arguments) {
    if let Some(sink) = SINK.get().filter(|sink| sink.enabled()) {
        sink.write(message);
    }
}

/// Writes one timestamped line. The arguments are not evaluated while the log is off.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::log::enabled() {
            $crate::log::write(::std::format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::settings::tests::TempDir;

    fn is_stamped(line: &str, message: &str) -> bool {
        let shape: String = line
            .chars()
            .take(15)
            .map(|c| if c.is_ascii_digit() { '0' } else { c })
            .collect();
        shape == "[00:00:00.000] " && &line[15..] == message
    }

    #[test]
    fn follows_the_setting_and_starts_empty() {
        let dir = TempDir::new();
        let path = dir.path().join("hyprv.log");
        fs::write(&path, "previous launch").unwrap();
        let settings = Settings::load(dir.path().to_owned());
        let sink = Sink::new(&settings);

        settings.set_logging_enabled(false);
        assert!(!sink.enabled());
        assert_eq!(fs::read_to_string(&path).unwrap(), "previous launch");

        settings.set_logging_enabled(true);
        assert!(sink.enabled());
        sink.write(format_args!("[main] caf\u{e9} {}", 7));
        // Readable while still open for writing.
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("\r\n"));
        assert!(
            is_stamped(text.trim_end(), "[main] caf\u{e9} 7"),
            "{text:?}"
        );
        assert!(OpenOptions::new().write(true).open(&path).is_err());
    }

    #[test]
    fn concurrent_lines_stay_whole() {
        let dir = TempDir::new();
        let settings = Settings::load(dir.path().to_owned());
        let sink = Sink::new(&settings);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let sink = &sink;
                scope.spawn(move || {
                    for line in 0..100 {
                        sink.write(format_args!("thread {thread} line {line}"));
                    }
                });
            }
        });
        let text = fs::read_to_string(dir.path().join("hyprv.log")).unwrap();
        let mut seen: Vec<&str> = text.lines().map(|line| &line[15..]).collect();
        let mut expected: Vec<String> = (0..8)
            .flat_map(|t| (0..100).map(move |l| format!("thread {t} line {l}")))
            .collect();
        seen.sort_unstable();
        expected.sort_unstable();
        assert_eq!(seen, expected);
    }

    #[test]
    fn arguments_are_not_evaluated_while_off() {
        let mut evaluated = false;
        crate::log!("{}", {
            evaluated = true;
            1
        });
        assert!(!evaluated);
    }
}
