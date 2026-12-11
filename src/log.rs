use chrono::Local;
use qrcode::{render::unicode, QrCode};
use std::io::IsTerminal;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Success,
    Info,
    Warn,
    Error,
    Muted,
}

fn use_color() -> bool {
    static USE_COLOR: OnceLock<bool> = OnceLock::new();
    *USE_COLOR.get_or_init(|| {
        std::io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").map(|v| v != "dumb").unwrap_or(true)
    })
}

fn timestamp() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

pub fn status(label: &str, msg: &str, tone: Tone) {
    let ts = timestamp();
    let (sym, ansi_code) = match tone {
        Tone::Success => ("●", "\x1b[38;5;84m"),
        Tone::Info => ("◆", "\x1b[38;5;44m"),
        Tone::Warn => ("▲", "\x1b[38;5;220m"),
        Tone::Error => ("×", "\x1b[38;5;203m"),
        Tone::Muted => ("·", "\x1b[38;5;245m"),
    };
    if use_color() {
        let reset = "\x1b[0m";
        let dim = "\x1b[2m";
        let line = format!("{dim}{ts}{reset} {ansi_code}{sym} {label:<10}{reset} {msg}");
        if tone == Tone::Error || tone == Tone::Warn {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    } else {
        let line = format!("{ts} {sym} {label:<10} {msg}");
        if tone == Tone::Error || tone == Tone::Warn {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

pub fn section(title: &str) {
    if use_color() {
        println!("\n\x1b[1m\x1b[38;5;44m── {title} ──\x1b[0m");
    } else {
        println!("\n── {title} ──");
    }
}

pub fn print_qr(code: &str) {
    if let Ok(qr) = QrCode::new(code.as_bytes()) {
        let s = qr
            .render::<unicode::Dense1x2>()
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .build();
        println!("{s}");
    }
}

pub fn info(msg: &str) {
    status("info", msg, Tone::Info);
}

pub fn warn(msg: &str) {
    status("warn", msg, Tone::Warn);
}

pub fn error(msg: &str) {
    status("error", msg, Tone::Error);
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::log::info(&format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::log::warn(&format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::log::error(&format!($($arg)*))
    };
}
