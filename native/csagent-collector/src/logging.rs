//! Small rotating event log. It records event IDs and counters, never text.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::OnceLock;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

static LOG_PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

/// Initialize the collector log beside other local collector state.
pub fn initialize(directory: &str) {
    let path = Path::new(directory).join("collector.log");
    if std::fs::create_dir_all(directory).is_err() {
        return;
    }
    let _ = LOG_PATH.set(Mutex::new(Some(path)));
}

/// Install a panic hook that records the panic location before aborting.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_default();
        let message = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "non-string panic payload".to_string()
        };
        error("panic", &[("location", &location), ("message", &message)]);
    }));
}

/// Write an informational collector lifecycle event.
pub fn info(event: &str, fields: &[(&str, &str)]) {
    write("INFO", event, fields);
}

/// Write a recoverable collector warning.
pub fn warn(event: &str, fields: &[(&str, &str)]) {
    write("WARN", event, fields);
}

/// Write a collector error.
pub fn error(event: &str, fields: &[(&str, &str)]) {
    write("ERROR", event, fields);
}

fn write(level: &str, event: &str, fields: &[(&str, &str)]) {
    let mut line = format!(
        "{} {level} {event}",
        csagent_proto::unix_millis_to_rfc3339(now_millis())
    );
    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(&encode(value));
    }
    line.push('\n');

    let path = LOG_PATH
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(path) = path {
        if append_and_rotate(&path, line.as_bytes()).is_err() {
            return;
        }
    }
    eprint!("{line}");
}

fn append_and_rotate(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    if std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
        > MAX_LOG_BYTES
    {
        let backup = path.with_file_name(format!(
            "{}.1",
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "collector.log".to_string())
        ));
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(path, &backup);
    }
    Ok(())
}

fn encode(value: &str) -> String {
    let safe = value.replace('\r', "\\r").replace('\n', "\\n");
    if safe.contains([' ', '"', '=']) {
        format!("\"{}\"", safe.replace('"', "\\\""))
    } else {
        safe
    }
}

pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_complex_log_values_and_escapes_lines() {
        assert_eq!(encode("plain"), "plain");
        assert_eq!(encode("has space"), "\"has space\"");
        assert_eq!(encode("line\nbreak"), "line\\nbreak");
        assert_eq!(encode("key=value"), "\"key=value\"");
    }
}
